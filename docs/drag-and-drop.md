# Drag and drop

You can drop files from File Explorer onto Pedalboard Host to add plugins, play sound files or open a patch.

## Add plugins and sound files to the board

Drop plugin files or sound files onto the board. They are added where you let go.

- **Plugins** (`.dll` and `.vst3` files, and `.vst3` bundles) each become a processor box. If several plugins are dropped together, each box is placed 100 px right of and below the one before it.
  - Plugins already in **Options → Plugin List** are added straight away.
  - New plugin files are examined in a separate process, the same way as a scan from the plugin list, so a crashing plugin can't take the host down. The pointer shows that the host is busy until they're ready. The plugins found are added to the plugin list.
  - A dropped folder is searched for plugins only when at least one plugin file is dropped with it.
- **Sound files** (`.wav`, `.aif`, `.aiff`, `.flac`, `.ogg`, `.mp3` and `.wma`) each get their own [File Player](built-in-processors.md#sound-files) that plays the file. File Players are placed after any plugins from the same drop.
- Other files in the drop are ignored.

File extensions are matched in any case, so `DELAY.DLL` counts as a plugin.

If a dropped file contains no plugin or a plugin can't be loaded, a message names the file. A sound file that can't be read is still added as a File Player, and a message explains why the file couldn't be read.

## Open a patch file

Drop a `.pdl` file anywhere below the menu bar to open it. This works like **File → Open**:

- If the current patch has unsaved changes, the host asks whether to save them first.
- The dropped file becomes the open file, so **Save** writes to it and the window title shows its name.
- If you drop several `.pdl` files, the last one that exists opens. Any files that can't be found are reported with a "Could not locate file" message.

If a drop onto the board includes plugin or sound files, the board adds them and any `.pdl` files in the same drop are ignored.

## When drops are ignored

Drops onto the menu bar, onto a dialog or menu that covers the window, or while a question is open are ignored.
