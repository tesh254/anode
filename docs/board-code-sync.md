# Keeping a board's code on this computer

## What works now

MicroPython and CircuitPython boards keep their source, so Anode can read it.

- **First connection:** the board's files are saved to a new private folder in
  `Documents/Anode`, and the project opens if nothing else is open.
- **Later connections:** a checksum of every file is compared with the last read.
  The same code leads back to the same folder, even on another board. Files that
  changed on the board are brought over.
- **Nothing is overwritten.** A local file is replaced only if it is still
  exactly what was last read. A file changed on both sides is left alone and
  named. A file deleted from the board stays here.
- **MicroPython asks first**, because reading stops the running program for a few
  seconds. The answer can be "always" for a board with a USB serial number.
  CircuitPython is read from its drive and needs no question.

`anode pull` does the same from a terminal. Agents cannot use it. The code is in
`anode-core/src/sync.rs`.

Limits: files over 256 KB, or past the first 200, are listed and not read. A
MicroPython program that ignores Ctrl-C cannot be read. A board that returns in
under a second is not seen as a new connection.

## C, C++ and Arduino

A compiled board holds machine code. The source is not in it and cannot be
recovered. What can work is recognising a program that Anode itself built.

1. **Remember uploads.** After a successful upload, store the board's identity,
   the project folder, its Git commit if there is one, and a checksum of the
   source files. This needs no reading and works for every runtime.
2. **Recognise on connection.** A board known by its USB serial number or chip
   address opens the folder it was last programmed from.
3. **Check it is still that program.** An ESP32 image carries a SHA-256 of its
   ELF in the app description, at a fixed offset. Reading that is enough to say
   "this is your build" or "something else was flashed since". It restarts the
   board, so it follows the same ask-first rule. On an RP2040, compare the start
   of flash through the bootloader.
4. **Optional source snapshot.** Keep a compressed copy of the source with each
   upload, so the exact version on a board can be opened later even after the
   folder has moved on.

Steps 1 and 2 are small and useful alone. Step 3 needs work per chip family.
Embedding the source in the firmware is possible and not planned: it costs flash
and hands the source to whoever holds the board.
