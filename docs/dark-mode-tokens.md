# Proposal: dark-mode surface and border tokens

**Status:** proposal for review. Nothing here is in `branding/tokens/` yet.

The brand kit defines light surfaces (`--nk-surface`, `--nk-border`) and text colours for dark backgrounds (`--nk-text-on-dark`, `--nk-text-on-dark-secondary`), but no dark surfaces or borders. The web UI follows the system's dark setting, and today it builds its dark theme from existing tokens only: Granite for both page and cards, and `--nk-text-secondary` as the card border. That works, but cards do not stand apart from the page, and the border is a text colour used for a line.

## Proposed additions

| Token | Value | Use |
| --- | --- | --- |
| `--nk-dark-surface` | `#1F2326` (Granite) | Page background |
| `--nk-dark-surface-raised` | `#2A2F33` | Cards, panels, inputs |
| `--nk-dark-border` | `#444C52` | Card and input borders, dividers |

Text stays on the existing tokens: `--nk-text-on-dark` (Glacier) and `--nk-text-on-dark-secondary`.

## Contrast (WCAG 2.x)

| Foreground | on Granite `#1F2326` | on raised `#2A2F33` |
| --- | --- | --- |
| Glacier `#EEF1EF` (text) | 13.9 : 1 | 11.9 : 1 |
| `#A7B0B4` (secondary text) | 7.2 : 1 | 6.1 : 1 |
| Rime `#B9C4C6` | 8.9 : 1 | 7.6 : 1 |
| Lichen `#C9622A` (accent) | 4.0 : 1 | 3.4 : 1 |
| `#444C52` (border) | 1.8 : 1 | 1.6 : 1 |

- All body and secondary text passes AA (4.5 : 1) on both surfaces.
- Lichen stays an accent: focus rings, the active tab marker, large headings at most. It is below 4.5 : 1 on both surfaces, as it is on Glacier (3.5 : 1), so it is not used for small text in either theme.
- Borders are decorative, so the 3 : 1 rule for meaningful graphics does not apply to them. Inputs also have a label and a focus ring.
- Raised and page surfaces differ by 1.17 : 1, enough to read as layers without lines everywhere.

## What changes in the UI if accepted

In `web/src/app.css`, the dark block would read:

```css
@media (prefers-color-scheme: dark) {
  :root {
    --page-bg: var(--nk-dark-surface);
    --card-bg: var(--nk-dark-surface-raised);
    --card-border: var(--nk-dark-border);
    --text: var(--nk-text-on-dark);
    --text-secondary: var(--nk-text-on-dark-secondary);
  }
}
```

and the three tokens would be added to `branding/tokens/tokens.css` and `tokens.json`.

## Not covered

Status colours (ok, warning, error). The kit has none, and the UI uses words and icons for state instead. A proposal for those can follow separately if wanted.
