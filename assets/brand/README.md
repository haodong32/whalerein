# WhaleRein Brand Assets

Canonical icon and mark assets for **WhaleRein**. All vector files are built
from pure circular arcs (6 primary circles + 2 tip fillet circles + 2 concentric
gap circles, zero Bézier curves, zero `<mask>` or `<filter>` elements) so they
render cleanly in Xcode, Apple Icon Composer, Figma, browsers, and print.

## Preview

| Default App Icon (Light) | Dark Mode App Icon | Construction Blueprint |
| :---: | :---: | :---: |
| <img src="png/whalerein-icon-1024.png" width="180" alt="WhaleRein Light App Icon"> | <img src="png/whalerein-icon-dark-1024.png" width="180" alt="WhaleRein Dark App Icon"> | <img src="png/whalerein-blueprint-1024.png" width="180" alt="WhaleRein Construction Blueprint"> |

## Asset catalog

### Vector sources (`svg/`)

| File | Variant | Intended use |
| --- | --- | --- |
| [`svg/whalerein-icon.svg`](svg/whalerein-icon.svg) | Full-bleed `1024×1024`, light background | Primary App Icon master (iOS Default, macOS, stores) |
| [`svg/whalerein-icon-dark.svg`](svg/whalerein-icon-dark.svg) | Full-bleed `1024×1024`, `#101010` dark background | Dark-mode App Icon (iOS Dark appearance, dark UIs) |
| [`svg/whalerein-icon-dev.svg`](svg/whalerein-icon-dev.svg) | Full-bleed `1024×1024`, near-black field, brand-gold mark | `dev` build-channel App Icon |
| [`svg/whalerein-icon-preview.svg`](svg/whalerein-icon-preview.svg) | Full-bleed `1024×1024`, near-black field, lime mark | `preview` build-channel App Icon |
| [`svg/whalerein-icon-rounded.svg`](svg/whalerein-icon-rounded.svg) | Rounded square with subtle border | README, documentation, slide decks |
| [`svg/whalerein-mark.svg`](svg/whalerein-mark.svg) | Transparent, `fill="currentColor"` | Web/CSS icons, UI components |
| [`svg/whalerein-mark-brand.svg`](svg/whalerein-mark-brand.svg) | Transparent, `#426DA8` | Apple Icon Composer foreground layer, iOS Dark transparent foreground |
| [`svg/whalerein-mark-dark.svg`](svg/whalerein-mark-dark.svg) | Transparent, `#202020` | Light documents, print, light-surface watermarks |
| [`svg/whalerein-mark-light.svg`](svg/whalerein-mark-light.svg) | Transparent, `#FFFFFF` | Dark surfaces, iOS Tinted foreground, macOS template |
| [`svg/whalerein-blueprint.svg`](svg/whalerein-blueprint.svg) | Drafting overlay | Compass-and-straightedge geometry reference |

### Raster exports (`png/`, tracked via Git LFS)

| File | Size | Format | Intended use |
| --- | --- | --- | --- |
| [`png/whalerein-icon-1024.png`](png/whalerein-icon-1024.png) | `1024×1024` | RGB (full-bleed) | Default App Icon master (Apple HIG ready) |
| [`png/whalerein-icon-dark-1024.png`](png/whalerein-icon-dark-1024.png) | `1024×1024` | RGB (full-bleed) | Dark-mode App Icon master |
| [`png/whalerein-icon-dev-1024.png`](png/whalerein-icon-dev-1024.png) | `1024×1024` | RGB (full-bleed) | `dev` channel App Icon (iOS asset catalog, store metadata) |
| [`png/whalerein-icon-preview-1024.png`](png/whalerein-icon-preview-1024.png) | `1024×1024` | RGB (full-bleed) | `preview` channel App Icon |
| [`png/whalerein-icon-tinted-1024.png`](png/whalerein-icon-tinted-1024.png) | `1024×1024` | RGBA (transparent) | iOS 18+ Tinted App Icon slot (`#FFFFFF` foreground) |
| [`png/whalerein-icon-512.png`](png/whalerein-icon-512.png) | `512×512` | RGB (full-bleed) | Desktop, PWA, profile avatars |
| [`png/whalerein-icon-192.png`](png/whalerein-icon-192.png) | `192×192` | RGB (full-bleed) | Web app manifests, medium previews |
| [`png/whalerein-mark-dark-512.png`](png/whalerein-mark-dark-512.png) | `512×512` | RGBA (transparent) | Light slides and documents |
| [`png/whalerein-mark-light-512.png`](png/whalerein-mark-light-512.png) | `512×512` | RGBA (transparent) | Dark slides and documents |
| [`png/whalerein-blueprint-1024.png`](png/whalerein-blueprint-1024.png) | `1024×1024` | RGB | Design spec and documentation |

## Color tokens

Use neutral marks by default for official product surfaces. Use the dark mark on light surfaces and the white mark on dark surfaces. The blue mark is available as a separate brand accent.

| Role | Light (Default) | Dark | Penpot token |
| --- | --- | --- | --- |
| Background (flat) | `#FFFFFF` | `#101010` | `color.surface.solid` / `ref.dark.canvas` |
| App icon mark | `#202020` | `#FFFFFF` | — |
| `dev` channel field | `#101010` | `#101010` | same as the dark app icon |
| `dev` channel mark | `#F2CC7B` | `#F2CC7B` | `color.accent.gold` (blueprint accent) |
| `preview` channel field | `#101010` | `#101010` | same as the dark app icon |
| `preview` channel mark | `#C6E86B` | `#C6E86B` | lime channel accent |
| Standalone monochrome mark | `#202020` | `#FFFFFF` | `color.text.primary` / `color.surface.solid` |

## Build-channel icons

| `dev` | `preview` |
| :---: | :---: |
| <img src="png/whalerein-icon-dev-1024.png" width="160" alt="WhaleRein dev-channel App Icon"> | <img src="png/whalerein-icon-preview-1024.png" width="160" alt="WhaleRein preview-channel App Icon"> |

All three icons share the exact same mark, geometry, optical centering and
clear space. Only the field and mark colors change, so the set reads as one
logo family instead of three separate products:

- `prod` — white field, near-black mark. The default identity.
- `dev` — near-black field, brand-gold mark (`#101010` / `#F2CC7B`). The gold
  is the blueprint accent already used in the brand kit; on near-black it
  reads as a warm "work in progress" without warning semantics.
- `preview` — the same near-black field as `dev`, with a lime mark
  (`#101010` / `#C6E86B`). Development builds share one dark field and the mark
  ink carries the channel; lime is unmistakable at launcher sizes and does not
  borrow the product blue.

Color is the only channel signal: there is no badge, glyph or text, so nothing
shrinks into noise at launcher sizes. The product icon is unchanged. Channel
icons deliberately ship without a dark-appearance variant: they are
development installs, and one consistent icon avoids a fourth set of assets to
maintain.

Platform wiring:

- **iOS** — `AppIconDev.appiconset` / `AppIconPreview.appiconset` in
  `apps/ios/WhaleRein/Resources/Assets.xcassets`, selected by
  `ASSETCATALOG_COMPILER_APPICON_NAME` per build configuration.
- **Android** — the adaptive-icon foreground references the
  `app_icon_mark` color, and `src/debug` / `src/preview` override
  `app_icon_background` + `app_icon_mark`; the shared foreground and the
  mark-only `ic_launcher_monochrome` layer never change. Only colors are
  overridden, so the channel icon cannot drift from the product geometry.

## Geometry specification

Constructed on a `1024×1024` grid with base module `u = 34 px`:

- **Main loop**: `C0_out` (`R = 6.0u = 204 px`) and `C0_in` (`R = 3.5u = 119 px`), center offset `(+0.35u, -0.10u)`.
- **Dorsal sweep**: `C1_top` (`R = 6.5u = 221 px`) and `C1_bot` (`R = 7.0u = 238 px`), externally tangent to `C0_out` and `C0_in` along parallel `-45°` rays.
- **Ventral sweep**: `C2_out` and `C2_in` (`R = 9.5u = 323 px` equal-radius crescent), internally tangent to `C0_out` (`96°`) and `C0_in` (`76°`).
- **Tip fillets**: `F1` and `F2` (`R = 0.25u = 8.5 px`), tangent to both sides of each fluke tip for a softly rounded termination while remaining pure circular-arc geometry.
- **Overpass cutout**: concentric circles at `C2_in` (`R - 28 px`) and `C2_out` (`R + 28 px`), giving a `28 px` (`2.73%`) negative-space separation that remains legible down to `29 pt`.
- **Safe zone**: rotated `-10°` and optically centered; maximum radius from canvas center `(512, 512)` is `375.7 px` (well inside Apple's `410 px` inner safe circle and `454 px` keyline circle).

## Usage guidelines

- **Apple platforms (iOS / iPadOS / Mac Catalyst)**: Supply full-bleed opaque `1024×1024` RGB assets for Default/Dark (`whalerein-icon-1024.png`, `whalerein-icon-dark-1024.png`) and transparent foreground assets for Tinted or Icon Composer (`whalerein-icon-tinted-1024.png`, `whalerein-mark-brand.svg`, `whalerein-mark-light.svg`). Never bake rounded corners or outer drop shadows into platform icons.
- **Preserve geometry**: Do not stretch, rotate, add outlines, or alter the overpass gap ratio.
- **Clear space**: Keep at least `15%` margin around the standalone mark (`whalerein-mark-*.svg`).

## Regenerating assets

[`generate.py`](generate.py) uses only the Python standard library and regenerates every file in `svg/` and `png/` deterministically:

```bash
python3 assets/brand/generate.py
```

## Copyright and license

Copyright (c) 2026 haodong32. All rights reserved.

The visual brand assets in `svg/` and `png/` are **not** licensed under `AGPL-3.0-only`. They may be used unmodified to refer to official WhaleRein software and documentation, but may not be modified or used as the branding of forks or third-party products without prior written permission. See [`LICENSE`](LICENSE) for the full terms.
