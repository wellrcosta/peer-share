# Fonts

Subsets embedded in the binary (Latin, punctuation, arrows; only the icons the UI uses).

| File | Source | License |
| --- | --- | --- |
| `Inter-Regular.ttf`, `Inter-SemiBold.ttf` | [Inter](https://github.com/rsms/inter) | SIL OFL 1.1 (`Inter-OFL.txt`) |
| `JetBrainsMono-Regular.ttf` | [JetBrains Mono 2.304](https://github.com/JetBrains/JetBrainsMono) | SIL OFL 1.1 (`JetBrainsMono-OFL.txt`) |
| `Phosphor.ttf` | [Phosphor Icons](https://phosphoricons.com) (regular weight) | MIT (`Phosphor-MIT.txt`) |

Made with fonttools:

```sh
TEXT="U+0020-007E,U+00A0-017F,U+2000-206F,U+2190-21FF,U+2200-22FF,U+25A0-25FF"
pyftsubset Inter-Regular.ttf --unicodes="$TEXT" --layout-features='kern,liga,calt' --output-file=Inter-Regular.ttf
pyftsubset Phosphor.ttf --unicodes="<codepoints in src/ui/theme.rs icons>" --output-file=Phosphor.ttf
```

Adding an icon to `src/ui/theme.rs` means re-subsetting `Phosphor.ttf` from the full font.
