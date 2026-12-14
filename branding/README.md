# Nunatak brand kit (v1.0)

Brand assets and rules for **Nunatak**, an open-source project that preserves open AI model weights and datasets so they can be restored ("replanted") if the originals disappear.

**Instructions for coding agents:** use the files in this folder exactly as they are. Do not redraw, retype, recolor or re-space the logo. When you need a value, take it from `tokens/`. When a rule below conflicts with a design idea, follow the rule.

`preview.png` shows the approved logo.

---

## 1. Which file to use

| Need | File |
|---|---|
| Logo in a site header, README banner or docs nav (light background) | `svg/lockup-horizontal.svg` |
| Same, on a dark background | `svg/lockup-horizontal-reversed.svg` |
| Square or centered placements (splash, about page, social card) | `svg/lockup-stacked.svg` / `-reversed.svg` |
| Mark only, recolored by CSS (inline in components) | `svg/mark-currentcolor.svg` |
| Mark only, fixed color | `svg/mark.svg` (granite) / `svg/mark-reversed.svg` (glacier) |
| Wordmark only (rare; prefer a lockup) | `svg/wordmark.svg` / `-reversed.svg` |
| App or launcher icon | `svg/app-icon.svg` (rounded tile), `svg/app-icon-fullbleed.svg` (square, for platforms that mask) |
| Browser favicon | `favicon/` (see section 4) |
| Raster fallbacks (markdown, social, email) | `png/` |

All text in the SVGs is converted to outlines, so no font is needed to render the logo.

## 2. Logo rules

**Construction.** The mark sits on a 64-unit grid: an uneven peak with two summits, then a gap, then a flat band of ice. The geometry is final:

```svg
<svg viewBox="0 0 64 64"><g fill="currentColor">
  <path d="M6 40 L25 9 L33 21 L40 14 L58 40 Z"/>
  <rect x="2" y="45" width="60" height="9" rx="1"/>
</g></svg>
```

**Clear space.** Keep at least **2× the ice band's height** free on every side of the mark or lockup. That is 18 units on the 64 grid, about 40% of the mark's visible height.

**Minimum sizes.**
- Mark: 16 px tall (favicon). Verified to read at that size.
- Horizontal lockup: 120 px wide.
- Stacked lockup: 64 px wide.
- Below those sizes, use the mark alone.

**Color.** Use one color per logo:
- Granite on light grounds.
- Glacier on Granite or other dark grounds.

**Do not:**
- Use Lichen, gradients, shadows, outlines or more than one color in the mark.
- Mirror, rotate, skew or stretch it, or change its proportions.
- Close the gap between the peak and the ice band, or make the peak symmetric. (Symmetric reads as the ⏏ eject icon.)
- Retype the wordmark in a live font when an SVG will do. If live text is unavoidable, use the `.nk-wordmark` class in `tokens/tokens.css`.
- Change the spacing or size ratio between the mark and the wordmark. Use the lockup files instead.
- Place the logo on busy photos or on mid-tone grounds where neither Granite nor Glacier reaches 4.5:1 contrast.

## 3. Tokens

`tokens/tokens.json` holds the source values, in W3C design-token format. `tokens/tokens.css` provides the same values as `--nk-*` custom properties.

| Token | Value | Use |
|---|---|---|
| Granite | `#1F2326` | Primary ink: logo, headings, dark surfaces |
| Glacier | `#EEF1EF` | Primary ground: page background, reversed logo |
| Rime | `#B9C4C6` | Borders, dividers, quiet fills |
| Lichen | `#C9622A` | **Accent only:** small highlights, focus or active states, one dot. Never large fills, never the logo |
| Surface | `#F8F9F8` | Cards on Glacier |
| Text secondary | `#5A6166` | Body-secondary on light grounds (5.6:1 on Glacier) |
| Text on dark, secondary | `#A7B0B4` | Secondary text on Granite (7:1) |

**Type.**
- Display: **Archivo**. The wordmark is weight 600, width 118, letter-spacing 0.16em, all caps.
- Body: **Inter**.
- Both are on Google Fonts:
  `https://fonts.googleapis.com/css2?family=Archivo:wdth,wght@62..125,100..900&family=Inter:wght@400;500;600&display=swap`

**Shape.** Card radius 20 px, tile radius 12 px, app-icon radius 22.3% of the tile.

**Tagline:** *Above the ice, the seed survives.*
**Descriptor:** *A seed vault for open intelligence.*

## 4. Snippets

**HTML head:**
```html
<link rel="icon" href="/favicon.ico" sizes="48x48">
<link rel="icon" href="/favicon.svg" type="image/svg+xml">
<link rel="apple-touch-icon" href="/apple-touch-icon.png">
<link rel="manifest" href="/site.webmanifest">
<meta name="theme-color" content="#1F2326">
```
`favicon.svg` switches to Glacier automatically when the browser chrome is dark.

**site.webmanifest:**
```json
{
  "name": "Nunatak",
  "short_name": "Nunatak",
  "icons": [
    { "src": "/icon-192.png", "sizes": "192x192", "type": "image/png" },
    { "src": "/icon-512.png", "sizes": "512x512", "type": "image/png" },
    { "src": "/icon-512-maskable.png", "sizes": "512x512", "type": "image/png", "purpose": "maskable" }
  ],
  "theme_color": "#1F2326",
  "background_color": "#EEF1EF",
  "display": "standalone"
}
```

**React (inline mark that inherits text color):**
```tsx
export function NunatakMark({ size = 24, title = "Nunatak" }: { size?: number; title?: string }) {
  return (
    <svg viewBox="0 0 64 64" width={size} height={size} role="img" aria-label={title}>
      <g fill="currentColor">
        <path d="M6 40 L25 9 L33 21 L40 14 L58 40 Z" />
        <rect x="2" y="45" width="60" height="9" rx="1" />
      </g>
    </svg>
  );
}
```

**GitHub README header (switches with the reader's GitHub theme):**
```html
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="branding/svg/lockup-horizontal-reversed.svg">
  <img alt="Nunatak" src="branding/svg/lockup-horizontal.svg" width="360">
</picture>
```

## 5. Tone

Serious, permanent, hopeful, community-owned. Present Nunatak as a public institution, not a startup:
- No hype words, no exclamation marks.
- No growth or SaaS language ("supercharge", "seamless").
- Keep the mission's metaphors (seed vault, ice, replanting) sparing and concrete.

## 6. Folder map

```
README.md          this file
preview.png        approved logo at a glance
svg/               master vectors (outlined text)
png/               raster exports: mark 16–512, lockups, wordmark, app icon 1024, GitHub social preview 1280x640
favicon/           favicon.ico (16/32/48), favicon.svg, apple-touch-icon.png, icon-192/512, icon-512-maskable
tokens/            tokens.json (W3C format), tokens.css (--nk-* variables)
```
