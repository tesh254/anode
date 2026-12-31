use super::*;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Condvar,
    },
};
#[derive(Default)]
pub struct Jobs(Mutex<VecDeque<Arc<Job>>>);
pub struct Job {
    pub id: String,
    pub kind: String,
    /// The board it runs on, or empty.
    pub device: String,
    /// Set when the job has no time limit: the client it must not outlive.
    pub tied_to: Option<String>,
    pub cancelled: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
    bus: Arc<Bus>,
}
struct State {
    state: &'static str,
    phase: Value,
    percent: Value,
    result: Value,
    error: Value,
    events: VecDeque<Value>,
    seq: u64,
    ended: u64,
    protected: bool,
    action: Value,
}
impl Jobs {
    pub fn create(
        &self,
        kind: &str,
        device: &str,
        tied_to: Option<String>,
        bus: Arc<Bus>,
    ) -> Arc<Job> {
        let j = Arc::new(Job {
            id: format!("job_{}", uuid::Uuid::new_v4()),
            kind: kind.into(),
            device: device.into(),
            tied_to,
            cancelled: AtomicBool::new(false),
            changed: Condvar::new(),
            bus,
            state: Mutex::new(State {
                state: "queued",
                phase: Value::Null,
                percent: Value::Null,
                result: Value::Null,
                error: Value::Null,
                action: Value::Null,
                events: Default::default(),
                seq: 0,
                ended: 0,
                protected: false,
            }),
        });
        let mut jobs = self.0.lock().unwrap();
        jobs.push_back(j.clone());
        Self::prune(&mut jobs);
        j
    }
    fn prune(j: &mut VecDeque<Arc<Job>>) {
        j.retain(|j| {
            let end = j.state.lock().unwrap().ended;
            end == 0 || now().saturating_sub(end) < 1800000
        });
        while j.len() > 50 {
            let Some(i) = j.iter().position(|j| j.state.lock().unwrap().ended != 0) else {
                break;
            };
            j.remove(i);
        }
    }
    pub fn get(&self, id: &str) -> Result<Arc<Job>, Value> {
        let mut j = self.0.lock().unwrap();
        Self::prune(&mut j);
        j.iter()
            .find(|j| j.id == id)
            .cloned()
            .ok_or_else(|| err("job_not_found", "Job not found"))
    }
    /// The program running on a board, if a job is running one.
    pub fn program(&self, device: &str) -> Option<Arc<Job>> {
        let jobs = self.0.lock().unwrap();
        jobs.iter()
            .find(|j| j.kind == "exec" && j.device == device && j.state.lock().unwrap().ended == 0)
            .cloned()
    }
    pub fn disconnect(&self, client: &str) {
        for j in self.0.lock().unwrap().iter() {
            if j.tied_to.as_deref() == Some(client) {
                let _ = j.cancel();
            }
        }
    }
    pub fn list(&self) -> Vec<Value> {
        let mut j = self.0.lock().unwrap();
        Self::prune(&mut j);
        j.iter().map(|j| j.view()).collect()
    }
    pub fn active(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .any(|j| j.state.lock().unwrap().ended == 0)
    }
}
impl Job {
    pub fn check(&self) -> Result<(), Value> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(err("cancelled", "Job cancelled"))
        } else {
            Ok(())
        }
    }
    pub fn protect(&self) -> Result<(), Value> {
        let mut s = self.state.lock().unwrap();
        self.check()?;
        s.protected = true;
        Ok(())
    }
    pub fn cancel(&self) -> Reply {
        let s = self.state.lock().unwrap();
        if s.ended == 0 {
            if s.protected {
                return Err(err(
                    "cancel_refused",
                    "A write in progress cannot be interrupted safely",
                ));
            }
            self.cancelled.store(true, Ordering::Release);
        }
        drop(s);
        Ok(self.view())
    }
    fn snapshot(&self, s: &State) -> Value {
        json!({"job_id":self.id,"kind":self.kind,"state":s.state,"phase":s.phase,"percent":s.percent,"action_required":s.action,"expected_duration_ms":self.expected_ms(),"result":s.result,"error":s.error,"poll":{"tool":"anode_job","arguments":{"action":"get","job_id":self.id}}})
    }
    pub fn view(&self) -> Value {
        self.snapshot(&self.state.lock().unwrap())
    }
    pub fn set(&self, state: &'static str, action: Value) {
        let mut s = self.state.lock().unwrap();
        s.state = state;
        if state == "waiting_for_user" {
            s.phase = json!("awaiting_volume");
        }
        s.action = action;
        self.bus.send("job.state", self.snapshot(&s));
        self.changed.notify_all();
    }
    /// For writes whose tool prints no phase of its own, such as a UF2 copy.
    pub fn phase(&self, phase: &str) {
        let mut s = self.state.lock().unwrap();
        s.phase = json!(phase);
        self.bus.send("job.state", self.snapshot(&s));
    }
    /// A rough figure for choosing a polling interval, not a promise.
    fn expected_ms(&self) -> u64 {
        match self.kind.as_str() {
            "identify" | "device_fs" => 5_000,
            "pull" => 10_000,
            "upload" | "exec" => 15_000,
            "flash" => 45_000,
            _ => 60_000,
        }
    }
    pub fn progress(&self, line: &str) {
        let mut s = self.state.lock().unwrap();
        if let Some(p) = crate::esp::progress_from_line(line) {
            s.phase = json!(match p.phase {
                "Downloading firmware" => "downloading",
                "Firmware downloaded" => "downloaded",
                "Connecting to the board" => "connecting",
                "Identifying the chip" => "identifying",
                "Preparing the board" => "preparing",
                "Erasing flash" => "erasing",
                "Writing firmware" => "writing",
                "Verified" => "verified",
                _ => "restarting",
            });
            s.percent = json!(p.percent);
        }
        if line.starts_with("Waiting for the board to restart") {
            s.phase = json!("settling")
        }
        s.seq += 1;
        let mut event = json!({"job_id":self.id,"cursor":s.seq,"phase":s.phase,"percent":s.percent,"line":clip(line,8192)});
        if line.contains("Retrying at 115200") {
            event["retry"] = json!({"reason":"link_unstable","baud":115200})
        }
        if s.events.len() == 2000 {
            s.events.remove(16);
        }
        s.events.push_back(event.clone());
        self.bus.send("job.progress", event);
    }
    pub fn output(&self, p: &Value) -> Value {
        let s = self.state.lock().unwrap();
        let cursor = p["cursor"].as_u64().unwrap_or(0);
        let mut bytes = 0;
        let events: Vec<_> = s
            .events
            .iter()
            .filter(|e| e["cursor"].as_u64().unwrap() > cursor)
            .take(p["limit"].as_u64().unwrap_or(2000).min(2000) as usize)
            .take_while(|e| {
                bytes += e.to_string().len();
                bytes < 450000
            })
            .collect();
        json!({"job_id":self.id,"events":events,"cursor":events.last().map(|e|e["cursor"].as_u64().unwrap()).unwrap_or(cursor),"elided":s.seq.saturating_sub(s.events.len() as u64)})
    }
    pub fn finish(&self, result: Reply) {
        let mut s = self.state.lock().unwrap();
        match result {
            Ok(r) => {
                s.state = "succeeded";
                s.result = r
            }
            Err(e) => {
                s.state = if e["code"] == "cancelled" {
                    "cancelled"
                } else {
                    "failed"
                };
                s.error = e
            }
        }
        s.ended = now();
        s.protected = false;
        self.bus.send("job.state", self.snapshot(&s));
        self.changed.notify_all();
    }
    pub fn wait(&self, ms: u64) -> Value {
        let s = self.state.lock().unwrap();
        let (s, _) = self
            .changed
            .wait_timeout_while(s, Duration::from_millis(ms.min(60000)), |s| s.ended == 0)
            .unwrap();
        self.snapshot(&s)
    }
}
pub fn clip(s: &str, max: usize) -> &str {
    let mut i = max.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1
    }
    &s[..i]
}
