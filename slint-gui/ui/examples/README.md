# UI Style Examples

Example styles for the voice dictation overlay. The daemon has the default style built in and
shows it when there is no `dictation.slint` in this directory's parent. Copy any style to
`dictation.slint` there to use it in place of the built-in one.

## Available Styles

### style1-default.slint
A copy of the built-in style. `voice-dictation config` writes it next to this README in your
config directory. The source tree keeps it as `slint-gui/ui/dictation.slint`, so the repository's
examples directory has no file by this name.

Full overlay with spectrum visualizer and transcription text.
- 380x90px rounded rectangle
- Spectrum bars + text display
- Best for: seeing real-time transcription

### style2-minimal.slint
Minimal horizontal pill with mirrored spectrum only.
- 200x40px pill shape
- Vertically mirrored spectrum bars (no text)
- Best for: unobtrusive visual feedback

## Customization

1. Copy the style you want:
   ```bash
   cp examples/style2-minimal.slint dictation.slint
   ```

2. The daemon will automatically reload when you save changes to `dictation.slint`.

3. Edit `dictation.slint` to customize colors, sizes, animations, etc.

## Creating Your Own Style

All styles must export a `Dictation` component with these properties:

```slint
export component Dictation inherits Window {
    in property <int> mode: 0;           // 0=hidden, 1=listening, 2=processing, 3=closing
    in property <[float]> spectrum;      // 8 frequency band values (0.0-1.0)
    in property <string> text;           // Transcription text
    in property <float> fade: 1.0;       // Overall opacity
    in property <float> closing-progress;// Collapse animation (0.0-1.0)
    in property <bool> pre-listening;    // True before audio starts
    in property <float> spinner-angle;   // Processing spinner rotation in degrees
    in property <float> progress;        // Typing progress (0.0-1.0)

    background: transparent;
    // ... your UI here
}
```

A `dictation.slint` that does not compile, has no `Dictation` component, or lacks one of these
properties is skipped: the daemon logs the reason and shows the built-in style.

### Showing that the text is being formatted

`formatting` is optional. It is true while the `llm_format` stage waits for its model, and `mode`
stays 2 during that time. The built-in style then writes "Formatting..." next to the spinner. A
style without this property, such as style2-minimal, keeps showing its processing spinner:

```slint
    in property <bool> formatting: false;
```

### Following the desktop colors

Two more properties are optional too. A style that declares both follows the desktop light or dark
preference and accent color, and the `[appearance]` section of `config.toml` can fix either one:

```slint
    in property <string> color-scheme: "dark";
    in property <color> accent-color: transparent;
```

`color-scheme` is `"dark"` or `"light"`. `accent-color` is the accent, or `transparent` when the
desktop has none and the config does not set one. Both shipped styles derive their surface, text
and accent colors from these two. A style without them keeps its own colors, and the daemon logs
that once when it loads the style.
