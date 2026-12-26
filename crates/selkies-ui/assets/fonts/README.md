# Fonts of the client interface

| Files | What for | License |
| --- | --- | --- |
| `NotoSans-*.ttf`, `NotoSansMono-*.ttf` | Text of a native program, for Latin, Greek, and Cyrillic; other scripts come from the system's fonts, and a page draws all text with the browser's | `OFL.txt` |
| `Phosphor.ttf` | The marks of `icons::ui` | `Phosphor-LICENSE.txt` |
| `PromptFont.ttf` | The buttons and keys of `icons::prompt` | `OFL.txt` |

The last two hold only the glyphs `src/icons.rs` names. After naming another one, cut them anew from the whole fonts
(Phosphor 2.1 and PromptFont 1.0):

```sh
points=$(grep -oE '\\u\{[0-9A-Fa-f]+\}' ../../src/icons.rs | tr -d '\\u{}' | paste -sd,)
for font in Phosphor PromptFont; do
  pyftsubset whole/$font.ttf --unicodes="$points" --output-file=$font.ttf --name-IDs='*' --notdef-outline --no-hinting --layout-features=''
done
```
