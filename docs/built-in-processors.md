# Built-in processors

Double-click an empty part of the canvas to add a processor. Besides VST2 and VST3 plugins, the host includes these processors:

| Processor | I/O | Description |
|---|---|---|
| **Level** | 2 in / 2 out | Gain dial, 0–2× (unity at the centre) |
| **Output Toggle** | 1 in / 2 out | Crossfades the signal between two outputs |
| **VU Meter** | 2 in | Stereo peak meter with an over light |
| **File Player** | 2 out | Plays WAV, AIFF, FLAC, Ogg Vorbis, MP3 and WMA files, with looping and sync to the main transport |
| **Audio Recorder** | 2 in | Records 16-bit stereo WAV at the device's sample rate |
| **Metronome** | 1 out | Sine clicks or custom accent/click samples, any time signature |
| **Looper** | 2 in / 2 out | Bar-quantised looping with auto-play, input/loop levels, seamless crossfaded joins, and the take saved as a sound file |

Notes:

- The Metronome uses the device's actual sample rate instead of assuming 44.1 kHz, as the original did.
- The Looper keeps each take in memory and also writes it as a 16-bit stereo WAV at the device's sample rate. The path is saved in the patch, and the take is reopened when the patch loads. If no file was chosen, the take is written under `%APPDATA%\PedalboardHost\Loops` as `loop-<time>.wav`. Choosing a file, or picking one from the recent list, uses that path instead, and the next take writes over it. A new take still stops at 120 seconds. The original is limited only by disk space. A file that can't be opened stays named in the box, and a message explains why.
- Built-in processors can save and load presets through the same preset bar and manager as plugins. See the [patch and preset guide](patches-and-presets.md).
- To add a File Player for a sound file, you can also drop the file onto the board. See [Drag and drop](drag-and-drop.md).

## Sound files

The File Player and the Metronome's accent and click sounds can use these formats:

| Format | Extensions | Decoded by |
|---|---|---|
| WAV | `.wav` | The host |
| AIFF and uncompressed AIFF-C | `.aif`, `.aiff` | The host |
| FLAC | `.flac` | The host (also when the file starts with an ID3 tag) |
| Ogg Vorbis | `.ogg` | The host |
| MP3 and WMA | `.mp3`, `.wma` | Windows' media decoders (Media Foundation) |

- The host checks a file's contents to work out its format, so a file with the wrong extension still plays.
- If the host can't read a WAV, FLAC or Ogg file itself, it tries Windows' decoders.
- Windows' decoders are loaded only when a file needs them. Windows "N" editions need the **Media Feature Pack** to play MP3 and WMA files.
- The whole sound is loaded into memory before it plays, so playback never waits for the disk.
- The file pickers offer the original's `*.wav;*.aif` filter first, plus an **All sound files** filter that includes every supported format.
- The Audio Recorder always writes WAV, so its save dialog offers WAV only.
- The file row on the File Player, Audio Recorder, Metronome and Looper lists recently used sound files, newest first. The list is shared and keeps 10 files. It is saved in `%APPDATA%\PedalboardHost\settings.json`. An empty list shows "(no recently selected files)".
