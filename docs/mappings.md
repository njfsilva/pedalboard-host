# MIDI, OSC and application mappings

Pedalboard Host can be controlled from the keyboard, MIDI controllers and OSC messages. There are two kinds of mapping:

- **Processor mappings** control one processor's parameters in the current patch.
- **Application mappings** run menu, patch and transport commands, and apply across all patches.

## Inputs

- **MIDI**: select MIDI devices in **Options → Audio Settings**.
  - Program Change messages can switch patches.
  - MMC messages can control the transport.
- **OSC**: enable **OSC Input** and set the UDP port in **Options → Misc Settings**. The default port is `5678`, and multicast is optional.

## Map a processor parameter

Click **m** on a processor box to map MIDI CCs or OSC messages to that processor's parameters. CC mappings support latch mode and lower/upper bounds.

The same window sets how MIDI reaches that processor. These choices are saved in the patch.

| Control | What it does |
|---|---|
| **MIDI Channel** | **Omni** delivers every channel. A channel from 1 to 16 keeps channel messages on that channel only. Timing and other system messages are delivered only on Omni. |
| **Override plugin's default MIDI behaviour** | Checked, MIDI from the Midi Input box is not sent to this processor: the cable from Midi Input's param pin is removed. Unchecked, that cable is added. Parameter mappings still apply either way. |
| **OSC MIDI Address** | A matching OSC message is turned into MIDI for this processor. Leave it blank to receive none. Type an address, or pick one from **Received**. |

An OSC MIDI message can carry a MIDI argument (the status byte and the two data bytes; the port byte is ignored), or three integers, or three floats. The result is filtered by **MIDI Channel**.

To send MIDI from one plugin into another, cable the first plugin's param pin to the second plugin's param pin. The notes the first plugin produces in each block are delivered to the second, then filtered by the second plugin's **MIDI Channel**. A plugin has to offer those notes; some only change sound and send nothing on. VST2 plugins pass on every channel message they emit. VST3 plugins pass note on, note off, polyphonic key pressure, controllers (CC), channel aftertouch, pitch bend, program change and the common system messages; other MIDI they generate is not passed on.

For an OSC parameter mapping, **Value** is which float in the message controls the parameter, counting from zero. Files from the original, and older files from this host that stored the plugin parameter in that field, still load.

## Map a shortcut or controller to a command

Open **Options → Application Mappings** and click **+** beside a command, such as **Patch → Next Patch** or **Main Transport → Tap Tempo**. Choose an input, then click **OK**.

| Input | How to assign it |
|---|---|
| Keyboard | Choose **Add Key Mapping** and press the shortcut. If another command uses it, confirming moves the shortcut to the new command. |
| MIDI footswitch or controller | Choose **Add MIDI CC Mapping**. Select **MIDI Learn** and operate the control, or pick its CC number. Leave **Channel** on **Any** or choose 1–16. Each matching CC message with a value of 65–127 runs the command. |
| OSC | Choose **Add Open Sound Control Mapping**. Type an address such as `/pedalboard/next` or pick one from **Received addresses**. **Parameter** counts float arguments from zero. The command runs when the selected float exceeds 0.5. |

To remove one assignment, click it and choose **Remove Mapping**. **Reset to defaults** clears custom assignments and restores the original keyboard shortcuts.

## Where mappings are stored

Application mappings are saved in `%APPDATA%\PedalboardHost\AppMappings.xml`. On first use, the host imports any existing Pedalboard2 application mappings and controller assignments from older rebuild settings.
