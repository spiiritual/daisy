# Daisy — UI design directions (2026-12-04)

Three distinct visual and interaction directions for `daisy-app`: the **in-game overlay** (`Shift+F2` or Siege's
"Open Overlay" button) and the **desktop launcher window**. Pick one, or take parts from several (see
[Mixing](#mixing--recommendation)). Nothing here is implemented yet.

| | **A · Instrument** | **B · Slip** | **C · Prompt** |
|---|---|---|---|
| One-liner | A cockpit gauge docked to the screen edge | Opaque paper tickets held up in front of the game | No navigation: type a verb, press Enter |
| Overlay shape | Full-height rail on the right; the game stays live beside it | Stack of opaque slips, bottom-left | Centered command bar; panels unfold under it |
| Surface | Smoked glass at 94% opacity, hairlines, no cards | Opaque warm paper, perforated edges, stamps | Dark ink-violet, one luminous bar |
| Signal color | Daisy yellow `#FFD23F` | Vermilion stamp `#D9412B` | Chartreuse `#C8F03C` |
| Type | Barlow Semi Condensed + Iosevka | Fraunces + IBM Plex Sans/Mono | Schibsted Grotesk + Commit Mono |
| Best at | Glanceable status, mouse + keys | Readability over chaotic scenes | Fastest open, act, close |
| Risk | Can feel austere | Light UI in a dark game; strong personality | Relies on users learning the verbs |

---

## Ground rules (all directions)

These come from the environment, not from taste, so every direction follows them.

1. **Readable over any frame of Siege.** Don't rely on translucency for legibility. Body text sits on a surface with at least
   88% opacity, or on a scrim plus a surface. Body text has at least 7:1 contrast against the surface, and secondary text at least 4.5:1.
2. **No per-element backdrop blur.** GPUI has no CSS-style `backdrop-filter`. `WindowBackgroundAppearance::Blurred`
   blurs behind the *whole window*, and the overlay window covers the game's whole client rect, so blur would smear the entire
   scene. All three directions use solid or near-solid surfaces plus a flat scrim instead.
3. **Toasts never take focus or input.** They live in a separate small window with
   `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` (alongside `win32.rs`). The player acts on them
   with a hotkey (`Shift+F2` opens the overlay focused on that invite), not with a click.
4. **Idle means zero frames.** No looping animation while the overlay is idle: no breathing dots, no shimmer. Animations run
   only on a state change (`with_animation`, 120–180 ms) and stop. Fewer frames is part of the anti-bloat promise.
5. **Keyboard parity.** Everything works without a mouse. `Esc` always closes. `Shift+F2` always toggles. List navigation is
   `↑/↓` *and* `j/k`. Each surface declares a `key_context`, and its bindings live in one keymap.
6. **Default toast anchors avoid Siege's HUD hot zones:** the killfeed (top-right), and the round timer and team roster (top-center).
   Every direction ships one default anchor plus a setting to move it.
7. **Tabular figures everywhere numbers change:** PIDs, timers, sizes, ping, timestamps. Use the mono face, or turn on the
   `tnum` OpenType feature on the sans face (`FontFeatures` on the `TextStyle`).

### Shared token schema (for `theme.rs`)

Every direction fills the same struct, so you can switch directions (or add a light/dark variant) by swapping one constructor.
Values below are written as `rgba(0xRRGGBBAA)` / `rgb(0xRRGGBB)` so they paste straight into GPUI.

```rust
pub struct Theme {
    // layers
    pub scrim: Hsla,            // full-window dim over the game while the overlay is open
    pub surface: Hsla,          // main panel
    pub surface_raised: Hsla,   // header, input, popover
    pub surface_hover: Hsla,
    pub surface_selected: Hsla,
    // lines
    pub hairline: Hsla,         // 1px dividers
    pub border_strong: Hsla,    // panel outline, input outline
    pub focus_ring: Hsla,
    // text
    pub text: Hsla, pub text_muted: Hsla, pub text_faint: Hsla, pub text_disabled: Hsla,
    // signal
    pub accent: Hsla, pub accent_fg: Hsla, pub accent_soft: Hsla,
    // presence + events
    pub online: Hsla, pub in_game: Hsla, pub away: Hsla, pub dnd: Hsla, pub offline: Hsla,
    pub invite: Hsla, pub danger: Hsla, pub success: Hsla,
    // depth
    pub shadow_panel: BoxShadow, pub shadow_toast: BoxShadow,
    // fonts
    pub font_ui: SharedString, pub font_display: SharedString, pub font_mono: SharedString,
}
```

---

## A · Instrument

### Concept & visual identity

**The overlay is an instrument, not a window.** It docks to the right edge as a full-height **rail** (380 px at 1080p,
scaling with game height). The game keeps rendering in the other ~80% of the screen under a light scrim. You can still see
the scene, but you can't click it.

What keeps it from looking like a web dashboard:

- **No cards and no rounded boxes.** Structure comes from 1 px hairlines and small **tick marks** at the ends of dividers,
  like a ruler or an altimeter. Corner radius is 0, except a 2 px radius on keycaps.
- **Numbered sections in mono:** `00 SESSION`, `01 SQUAD`, `02 FRIENDS`, `03 QUICK`. The number is also the jump key
  (`0`–`3`).
- **One signal color used sparingly.** Daisy yellow (the flower's center) marks only things you can act on *right now*:
  the focused row, a pending invite, and the Play button. Everything else is grayscale plus presence colors.
- **Selection is a 2 px yellow tick on the left edge** plus a faint yellow wash. It is never a filled pill.
- Status reads like telemetry: `PID 7084 · 01:42:13 · 1843`, right-aligned, in tabular mono.

### Color palette & tokens

| Token | Value | Notes |
|---|---|---|
| `scrim` | `rgba(0x05060847)` | 28%. The game stays readable on purpose |
| `surface` | `rgba(0x0E1013F0)` | 94%. Smoked glass without blur |
| `surface_raised` | `rgb(0x15181C)` | Header strip, filter input |
| `surface_hover` | `rgb(0x1C2026)` | |
| `surface_selected` | `rgba(0xFFD23F14)` | Plus a 2 px `accent` left border |
| `hairline` | `rgba(0xFFFFFF14)` | 8% white |
| `border_strong` | `rgba(0xFFFFFF29)` | Rail's left edge |
| `focus_ring` | `rgb(0xFFD23F)` | 1 px, inset |
| `text` | `rgb(0xECEEF0)` | |
| `text_muted` | `rgb(0xA4A9B0)` | |
| `text_faint` | `rgb(0x6B7179)` | Section labels, units |
| `text_disabled` | `rgb(0x464B52)` | |
| `accent` | `rgb(0xFFD23F)` | Daisy yellow |
| `accent_fg` | `rgb(0x14120A)` | Text on yellow |
| `accent_soft` | `rgba(0xFFD23F33)` | Toast countdown track |
| `online` | `rgb(0x5BE49B)` | |
| `in_game` | `rgb(0x8FD3FF)` | Ice blue. Reads as cold and busy, not as "join me" |
| `away` | `rgb(0xC9A86A)` | |
| `dnd` | `rgb(0xFF6B5B)` | |
| `offline` | `rgb(0x6B7179)` | Hollow dot `○`, not a gray filled dot |
| `invite` | `rgb(0xFFD23F)` | Same as `accent`: an invite *is* the call to action |
| `danger` | `rgb(0xFF5A4E)` | |
| `success` | `rgb(0x5BE49B)` | |
| `shadow_panel` | none | The rail is flush to the edge. Depth comes from `border_strong` |
| `shadow_toast` | `0 8 24 0 rgba(0x00000099)` | |

### Typography & density

- **UI:** *Barlow Semi Condensed* (OFL). It has a DIN / road-sign lineage, so it fits more text into 380 px and stays crisp at small sizes.
  Weights 500 and 600.
- **Mono:** *Iosevka Term* (OFL). Narrow and tabular. Used for section labels, PIDs, timers, keycaps, and the log tail.
- Sizes (overlay at 1080p): section label 11 / mono / `text_faint` / uppercase · row name 15 / 600 · row status 13 /
  `text_muted` · telemetry 13 / mono · header wordmark 14 / 600.
- **Density:** 32 px rows and 12 px horizontal padding. That's dense, but the rail is short-lived and scanned, not read.
- Fallback: `Segoe UI Variable Text` (turn on `tnum`) and `Cascadia Mono`.

### Overlay layout & interaction

```text
┌─────────────────────────────────────────────────────────┬────────────────────────────────┐
│                                                         │ DAISY ▍            ⇧F2 · ESC ✕ │
│                                                         ├┬──────────────────────────────┬┤
│                                                         │ 00 SESSION                     │
│                                                         │ Rainbow Six Siege       ● LIVE │
│                                                         │ PID 7084    01:42:13      1843 │
│        Siege, still rendering (scrim 28%)               ├┬──────────────────────────────┬┤
│                                                         │ 01 SQUAD                   2/5 │
│        Mouse is captured by Daisy;                      │▌ mar.kus  invited you   A · D  │
│        the game gets no input.                          │  ● you            Leader       │
│                                                         │  ● holt           In squad     │
│                                                         ├┬──────────────────────────────┬┤
│                                                         │ 02 FRIENDS           14 · 3 on │
│                                                         │ / filter…                      │
│                                                         │▌● vex_      In Siege        ↵  │
│                                                         │ ● nyx       Online             │
│                                                         │ ● quill     Away 12m           │
│                                                         │ ○ 11 offline                 ▸ │
│                                                         ├┬──────────────────────────────┬┤
│                                                         │ 03 QUICK   hotkey ⇧F2  toasts ◉│
│                                                         │ j/k move  ↵ invite  / find  0-3│
└─────────────────────────────────────────────────────────┴────────────────────────────────┘
```

- **Open:** the rail slides 24 px in from the right and fades in (140 ms, ease-out). The scrim fades in at the same time. **Close** is
  instant (0 ms) so the game gets the player back with no delay.
- **Focus model:** one list cursor moves through *all* sections (`j/k` crosses section boundaries), `0–3` jumps to a
  section, `/` focuses the filter, and `Enter` runs the row's primary verb (invite, accept, join). `A`/`D` accept or decline the
  focused invite. The `├┬…┬┤` ticks are decoration; the cursor never lands on them.
- **Toasts** (overlay closed, click-through) sit at the right edge at about 38% height, below the killfeed:

```text
                                                   ┌─────────────────────────────────┐
                                                   │▌ SQUAD INVITE           00:14   │
                                                   │  mar.kus → Rainbow Six Siege    │
                                                   │  ⇧F2 to answer                  │
                                                   │▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔        │  ← countdown hairline, shrinks
                                                   └─────────────────────────────────┘
```

  Toasts are 320 px wide, use `surface` at 96%, a 3 px `accent` tick, and a mono countdown. At most 3 stack downward, and the oldest one
  collapses into a `+2` chip. A friend coming online is a one-line toast with no tick that lasts 3 s. Invites stay up until answered or expired.

### Desktop launcher layout

There is **no sidebar**. Navigation is a top tab strip with numbered tabs, and telemetry sits in a status strip like an instrument panel.

```text
┌──────────────────────────────────────────────────────────────────────────────────────────┐
│ DAISY ▍  1 LIBRARY   2 FRIENDS   3 SERVICES   4 SETTINGS                    nyx ● ─ □ ✕  │
├──────────────────────────────────────────────────────────────────────────────────────────┤
│ daemon ● up 3h12m   upcswap ● swapped (upc.real.exe kept)   pipe terminal_1   RAM 18 MB  │
├────────────────────────────────────────────┬─────────────────────────────────────────────┤
│ TITLE                   SIZE   VER   LAST  │                                             │
│────────────────────────────────────────────│         [ key art, bleeds to edges ]        │
│▌Rainbow Six Siege     92.4G  Y10S4   today │                                             │
│ For Honor             61.0G  2.51.1  14d   │ Rainbow Six Siege                           │
│ The Crew Motorfest    —      owned   —     │ 1843 · installed · D:\Games\R6S             │
│ Anno 1800             —      owned   —     │                                             │
│                                            │  ┌──────────────┐                           │
│                                            │  │    ▶ PLAY    │  verify · folder · ⋯      │
│ / filter    i installed   o owned          │  └──────────────┘                           │
├────────────────────────────────────────────┴─────────────────────────────────────────────┤
│ log  12:04:31.220  demux  ownership_service  ok (4 titles)                         ▴ tail│
└──────────────────────────────────────────────────────────────────────────────────────────┘
```

- The library is a **typographic table, not a grid of covers**. Art appears only in the detail pane, once and large.
- **Friends (2)** reuses the overlay's rail component unchanged. It docks right at 380 px when the window is wider than 1100 px.
- **Services (3)** shows the daemon, `upcswap` (swap / restore buttons, path check), the pipes, and the demux channels as one telemetry table.
- **Log tail:** a single mono line pinned at the bottom. `▴` expands it to a full pane with a filter.

### Why it works in GPUI

- Hairlines and ticks are just `border_b_1()` / `border_l_2()` with `hairline` / `accent`. There are no shadows to tune, so it's cheap
  to draw and looks the same at 100% and 150% scaling.
- The rail is a single `div().absolute().right_0().h_full().w(px(380.))` inside the full-screen overlay window. The scrim
  is the window root's background. No extra windows are needed except the toast window.
- `uniform_list` virtualizes friends. Rows have a fixed 32 px height, which is exactly what `uniform_list` wants.
- Keyboard: `key_context("Rail")`, `actions!(rail, [Next, Prev, Jump0, Jump1, Jump2, Jump3, Primary, Accept, Decline])`,
  with `KeyBinding::new("j", Next, Some("Rail"))` and so on. The cursor state lives in the view, not in focus handles per row.
- Countdown: one `with_animation` on the toast's width fraction. It only runs while a toast exists.

---

## B · Slip

### Concept & visual identity

**Go opaque.** Over a scene full of muzzle flash, smoke, and destruction, any translucency loses. Slip holds up **paper**:
warm, fully opaque tickets with ink-black type. It's the most legible thing you can put over a game, and nothing else in gaming
looks like it.

- Each overlay unit is a **slip**: a boarding-pass-style card with a **perforated edge** (dashed hairline plus two half-circle
  notches) that separates the stub from the body.
- Status is shown with **stamps**: `IN GAME`, `INVITED`, `ACCEPTED`. They're uppercase mono inside a 1.5 px outlined box,
  colored like ink. Accepting an invite "punches" it: a stamp scales from 1.15 to 1.0 in 160 ms.
- Ticket numbers carry real data: the session slip's stub reads `NO. 1843 · PID 7084`.
- **Display serif for names**, which no launcher does. It gives friends' names weight.
- **Dark variant "Carbon"** for the desktop launcher at night: charcoal paper, cream ink, the same stamps.

### Color palette & tokens

**Paper** (overlay default):

| Token | Value | Notes |
|---|---|---|
| `scrim` | `rgba(0x14110D8C)` | 55% warm-dark. The paper pops and the game recedes |
| `surface` | `rgb(0xF3EEE4)` | Paper |
| `surface_raised` | `rgb(0xFBF8F2)` | Focused slip, input |
| `surface_hover` | `rgb(0xEBE5D8)` | |
| `surface_selected` | `rgb(0xE6DFCF)` | Plus a 2 px `text` underline on the name |
| `hairline` | `rgba(0x1B191626)` | 15% ink. Rules and perforation |
| `border_strong` | `rgba(0x1B191659)` | Stamp outlines |
| `focus_ring` | `rgb(0x1B1916)` | 2 px ink outline, offset 2 px |
| `text` | `rgb(0x1B1916)` | Ink (15.6:1 on paper) |
| `text_muted` | `rgb(0x57524A)` | |
| `text_faint` | `rgb(0x8C857A)` | |
| `text_disabled` | `rgb(0xB5AE9F)` | |
| `accent` | `rgb(0xD9412B)` | Vermilion stamp |
| `accent_fg` | `rgb(0xFBF8F2)` | |
| `accent_soft` | `rgba(0xD9412B1F)` | |
| `online` | `rgb(0x2F8F4E)` | Ink green |
| `in_game` | `rgb(0x3A3FB5)` | Indigo ink, used for stamps and dots only, never for fills |
| `away` | `rgb(0xB7862B)` | Ochre |
| `dnd` | `rgb(0x9E2B4A)` | Wine |
| `offline` | `rgb(0x8C857A)` | |
| `invite` | `rgb(0xD9412B)` | |
| `danger` | `rgb(0xB3261E)` | |
| `success` | `rgb(0x2F8F4E)` | |
| `shadow_panel` | `0 1 0 0 rgba(0x00000026)`, `0 12 32 -4 rgba(0x000000A6)` | A tight contact shadow plus a long drop, like paper on a desk |
| `shadow_toast` | `0 6 18 -2 rgba(0x00000099)` | |

**Carbon** (dark variant): `surface rgb(0x1E1C19)`, `surface_raised rgb(0x272420)`, `text rgb(0xEFE9DD)`,
`text_muted rgb(0xB0A898)`, `hairline rgba(0xEFE9DD1F)`, `accent rgb(0xFF6A4D)`, `online rgb(0x6CCB8B)`,
`in_game rgb(0x9DA2FF)`, `away rgb(0xE0B45A)`.

### Typography & density

- **Display:** *Fraunces* (OFL), using static instances at 9pt and 72pt optical size. Weight 600 for names and game titles. Load static
  instances rather than the variable font, because GPUI doesn't expose arbitrary variation axes.
- **UI:** *IBM Plex Sans* 400 and 500. **Mono:** *IBM Plex Mono* 500 for stamps, ticket numbers, PIDs, and times. It's one superfamily,
  so the metrics agree.
- Sizes: slip title (friend name, game) 18 / Fraunces 600 · body 14 / Plex Sans · stub data 12 / Plex Mono, uppercase ·
  stamp 11 / Plex Mono 500, uppercase.
- **Density:** generous. Rows are 40 px. Each slip is a chunk you glance at, so the whitespace is what keeps it calm over a chaotic frame.

### Overlay layout & interaction

```text
┌──────────────────────────────────────────────────────────────────────────────────────────┐
│  ┌─────────────────────────────────┬──────────┐                                          │
│  │ Rainbow Six Siege               ┊ NO. 1843 │                                          │
│  │ playing since 22:41             ┊ PID 7084 │                                          │
│  │ ┌─────────┐                     ┊ 01:42:13 │       Siege, darkened (scrim 55%)        │
│  │ │ IN GAME │                     ┊          │                                          │
│  └─┴─────────┴─────────────────────┴──────────┘                                          │
│  ┌────────────────────────────────────────────┐                                          │
│  │ Squad                                 2 / 5│                                          │
│  │ mar.kus wants you in.    ┌─────────┐       │                                          │
│  │                          │ INVITED │       │                                          │
│  │ ↵ accept    ⌫ decline    └─────────┘       │                                          │
│  ├┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┤                                          │
│  │ you · holt                       in squad  │                                          │
│  └────────────────────────────────────────────┘                                          │
│  ┌────────────────────────────────────────────┐                                          │
│  │ Friends                      3 of 14 here  │                                          │
│  │ vex_          ● in Siege            invite │                                          │
│  │ nyx           ● online              invite │                                          │
│  │ quill         ● away · 12m                 │                                          │
│  │ ┄┄ 11 offline ┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄ │                                          │
│  └────────────────────────────────────────────┘     Tab next slip · ↑↓ row · Esc close   │
└──────────────────────────────────────────────────────────────────────────────────────────┘
```

- Slips stack in the **left third** (440 px). Each one is its own focus group. `Tab` / `Shift+Tab` moves between slips, and the
  focused slip *lifts*: `surface_raised`, a stronger shadow, and a 2 px upward offset. `↑/↓` moves within a slip. Every row shows its verb
  ("invite") as plain text, and `Enter` runs it.
- **Open:** slips arrive one after another from the left, 30 ms apart, 160 ms each. The stagger is the signature moment. **Close:** instant.
- **Toasts** are small tear-off slips at the left edge, at about 30% height. That's clear of the killfeed and roster, and Siege's chat is
  transient there.

```text
  ┌──────────────────────────┬────────┐
  │ mar.kus                  ┊ SQUAD  │
  │ invited you to a squad   ┊ 00:14  │
  │ ⇧F2 answer               ┊        │
  └──────────────────────────┴────────┘
```

  Toasts are opaque paper with `shadow_toast`. They slide in 16 px, and when the timer runs out the stub "tears": the toast fades and drops 8 px.

### Desktop launcher layout

The window is laid out like a **catalog spread**: a feature page on the left and an index on the right. It uses the Carbon variant by default
and Paper in light mode.

```text
┌──────────────────────────────────────────────────────────────────────────────────────────┐
│ Daisy                                          Library · Friends · Settings   nyx  ─ □ ✕ │
├───────────────────────────────────────────┬──────────────────────────────────────────────┤
│                                           │ INDEX                                        │
│   Rainbow Six                             │                                              │
│   Siege                                   │ Rainbow Six Siege ··········· 92.4 GB   PLAY │
│                                           │ For Honor ··················· 61.0 GB   PLAY │
│   ┌─────────────────────────────────┐     │ The Crew Motorfest ············ owned    GET │
│   │                                 │     │ Anno 1800 ····················· owned    GET │
│   │        key art, framed          │     │                                              │
│   │        (plate with margin)      │     │ FRIENDS HERE                                 │
│   │                                 │     │ vex_  in Siege   ·   nyx  online             │
│   └─────────────────────────────────┘     │                                              │
│   No. 1843 · Y10S4 · D:\Games\R6S         │                                              │
│                                           │                                              │
│   ┌────────────┐                          │                                              │
│   │  PLAY  ▶   │  verify · open folder    │                                              │
│   └────────────┘                          │                                              │
├───────────────────────────────────────────┴──────────────────────────────────────────────┤
│ ¹ daemon connected · ² upcswap active, real launcher kept as upc.real.exe · ³ logs ▸     │
└──────────────────────────────────────────────────────────────────────────────────────────┘
```

- The index uses **dot leaders** (`····`), set in the mono face so they line up.
- Status lives in **footnotes**: daemon, `upcswap`, and logs are numbered notes, and clicking one (or pressing `1`–`3`) opens it as an
  "appendix" page with full detail, swap/restore controls, and the filterable log.
- **Play** is the only vermilion fill in the window.

### Why it works in GPUI

- An opaque surface means no blending cost and no legibility math against an unknown background. It's the most robust option on any scene.
- Paper depth is two stacked `BoxShadow`s (GPUI's `box_shadow` takes a `Vec`). It draws in one pass with no images.
- Perforation: use `border_dashed()` if the pinned GPUI revision has it. Otherwise draw a `canvas` row of 4 × 1 px quads with
  `paint_quad`. The notches are two 10 px circles in the `scrim` color, absolutely positioned and overlapping the edge.
- The stagger is `with_animation` per slip with a delay based on its index. It runs once per open.
- Each slip gets a `FocusHandle` plus `tab_index`. `Tab` order is the document order, and `key_context("Slip")` scopes `↑/↓`/`Enter`.
- Risk: a light overlay in a dark game is intentional, but some players will want Carbon in the overlay too. It's the same tokens, swapped.

---

## C · Prompt

### Concept & visual identity

**There is nothing to navigate.** `Shift+F2` opens one input in the upper third of the screen. Every action is a verb you type:
`inv vex` invites vex_, `acc` accepts the pending invite, `join nyx`, `hk` changes the hotkey, `logs`. Typing nothing gives you the
useful default view: pending invites first, then friends in game, then friends online. Open → type → Enter → closed in under a second.

- **The bar is the brand.** It's a luminous 56 px input with a chartreuse caret and a thin chartreuse underline that fills while
  results resolve. Everything else hangs from it.
- **Petals for squad state.** Five small petal-shaped segments around the Daisy mark at the bar's left end show squad slots
  (filled = member, outlined = open, pulsing once = an invite just arrived). It's the app's name used as an instrument, not decoration.
- **Verb chips** on each result (`↵ invite`, `⇥ more`) teach the commands as you go. After a week you'll stop reading them.
- A **session ribbon** runs along the top edge whenever the overlay is open: a quiet 28 px band with game, PID, session time, and petals.

### Color palette & tokens

| Token | Value | Notes |
|---|---|---|
| `scrim` | `rgba(0x07060B73)` | 45%, cool violet-black |
| `surface` | `rgba(0x121019F2)` | 95% ink-violet |
| `surface_raised` | `rgb(0x1A1724)` | The bar |
| `surface_hover` | `rgb(0x221E2E)` | |
| `surface_selected` | `rgba(0xC8F03C17)` | Plus `text` at full brightness |
| `hairline` | `rgba(0xFFFFFF12)` | |
| `border_strong` | `rgba(0xFFFFFF24)` | Bar outline |
| `focus_ring` | `rgb(0xC8F03C)` | Bar underline, 2 px |
| `text` | `rgb(0xF3F0FA)` | Petal white |
| `text_muted` | `rgb(0xABA5BC)` | |
| `text_faint` | `rgb(0x6E6880)` | Placeholder, hints |
| `text_disabled` | `rgb(0x4A4558)` | |
| `accent` | `rgb(0xC8F03C)` | Chartreuse. Rare in game HUDs (Siege leans orange/blue/white) |
| `accent_fg` | `rgb(0x12140A)` | |
| `accent_soft` | `rgba(0xC8F03C29)` | Match highlight behind typed characters |
| `online` | `rgb(0x4FE3C1)` | Aqua mint |
| `in_game` | `rgb(0xB49BFF)` | Lavender |
| `away` | `rgb(0xF2B84B)` | |
| `dnd` | `rgb(0xFF5F6D)` | |
| `offline` | `rgb(0x6E6880)` | |
| `invite` | `rgb(0xC8F03C)` | Same as `accent` |
| `danger` | `rgb(0xFF5F6D)` | |
| `success` | `rgb(0x4FE3C1)` | |
| `shadow_panel` | `0 24 64 -8 rgba(0x000000B3)`, `0 0 0 1 rgba(0xFFFFFF0F)` | A big soft drop plus a 1 px inner ring as the edge highlight |
| `shadow_toast` | `0 10 28 -6 rgba(0x000000B3)` | |

### Typography & density

- **UI:** *Schibsted Grotesk* (OFL). Its rounded, slightly quirky grotesk shapes are friendlier than Inter and less common. Weights 400, 500, 600.
- **Mono:** *Commit Mono* (OFL). Neutral, with excellent tabular figures. Used for verbs, keycaps, PIDs, timers, and the log pane.
- Sizes: bar input 22 / 500 · result name 15 / 500 · result meta 13 / `text_muted` · verb chip 12 / mono · ribbon 12 /
  mono.
- **Density:** a compact list (36 px rows, 8 results visible) under a large input. The contrast between them is what makes it feel fast.
- **Matched characters** in results use `accent_soft` behind them and full `text` color, so fuzzy matches are explained visually.

### Overlay layout & interaction

```text
┌──────────────────────────────────────────────────────────────────────────────────────────┐
│ ✿ ◆◆◇◇◇  Rainbow Six Siege   PID 7084   01:42:13                  ⇧F2 toggle · Esc close │ ← ribbon
│                                                                                          │
│                Siege, dimmed (scrim 45%)                                                 │
│                                                                                          │
│              ┌──────────────────────────────────────────────────────────┐                │
│              │ ✿  inv v▍                                                │  ← the bar     │
│              │▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔│                │
│              │ INVITE                                                   │                │
│              │▌● vex_          in Siege · ranked          ↵ invite  ⇥   │                │
│              │ ● velvet        online                     ↵ invite      │                │
│              │ ○ vandal        offline 3d                   —           │                │
│              │──────────────────────────────────────────────────────────│                │
│              │ PENDING                                                  │                │
│              │ ✉ mar.kus invited you · 00:14              ⌃↵ accept     │                │
│              └──────────────────────────────────────────────────────────┘                │
│                                                                                          │
└──────────────────────────────────────────────────────────────────────────────────────────┘
```

- **Open:** the bar drops 8 px and fades in (120 ms), and the input is focused immediately, so the first keystroke is never lost.
  **Close:** instant.
- **Grammar:** `<verb> <target>`. Both parts are optional and both are fuzzy-matched. Typing a name with no verb suggests the default verb for
  that friend's state (in game → `join`, online → `invite`). `⇥` opens a detail panel to the right of the bar: profile, recent
  sessions, and secondary verbs (remove, block, copy ID).
- **Always-available verbs:** `acc`/`dec` (pending invite), `inv`, `join`, `kick`, `leave`, `hk` (hotkey), `toasts on|off`,
  `logs`, `swap status`. `?` lists them.
- **Toasts:** a *ticker* at bottom-center, as pill-shaped strips that stack upward (max 3). That keeps them away from the top HUD zones.

```text
                     ┌────────────────────────────────────────────────┐
                     │ ✿ ◆◆◇◇◇  mar.kus invited you   ⇧F2 ↵  00:14    │
                     └────────────────────────────────────────────────┘
                          ┌──────────────────────────────────────┐
                          │ ● vex_ is now in Rainbow Six Siege   │
                          └──────────────────────────────────────┘
```

  Toasts are 36 px tall, `surface` at 95%, with radius 18 (a full pill; this is the only round shape in the system). For an invite toast, the
  overlay opens with `acc ` already typed, so `⇧F2` then `↵` accepts the invite in two keystrokes.

### Desktop launcher layout

The launcher is the same bar, made permanent, with a **shelf** of games under it instead of a grid.

```text
┌──────────────────────────────────────────────────────────────────────────────────────────┐
│ ✿ Daisy                                                                     nyx ●  ─ □ ✕ │
│ ┌──────────────────────────────────────────────────────────────────────────────────────┐ │
│ │ ✿  type a game, a friend, or a command…                                         ?    │ │
│ └──────────────────────────────────────────────────────────────────────────────────────┘ │
│                                                                                          │
│  ┌──┐┌──┐┌──────────────────────────────────────┐┌──┐┌──┐┌──┐                            │
│  │  ││  ││                                      ││  ││  ││  │   ← shelf: art spines,     │
│  │░░││▒▒││   Rainbow Six Siege                  ││▓▓││░░││▒▒│     the selected one       │
│  │░░││▒▒││   92.4 GB · Y10S4 · today            ││▓▓││░░││▒▒│     expands (←/→)          │
│  │░░││▒▒││   ┌──────────┐                       ││▓▓││░░││▒▒│                            │
│  │░░││▒▒││   │ ▶ Play   │  ↵                    ││▓▓││░░││▒▒│                            │
│  │  ││  ││   └──────────┘                       ││  ││  ││  │                            │
│  └──┘└──┘└──────────────────────────────────────┘└──┘└──┘└──┘                            │
│                                                                                          │
│  FRIENDS  ● vex_ in Siege   ● nyx online   ● quill away   +11                    ⇥ open  │
│ ──────────────────────────────────────────────────────────────────────────────────────── │
│  daemon ● 3h12m   upcswap ● active   RAM 18 MB                               `logs` ▸    │
└──────────────────────────────────────────────────────────────────────────────────────────┘
```

- **Shelf:** installed games are 56 px-wide spines of cropped key art. `←/→` moves, and the selected spine expands to 480 px with its title,
  metadata, and Play. Owned-but-not-installed games sit after a hairline gap, desaturated. Text is never rotated.
- Settings, logs, and swap controls are all **commands** in the bar (`hk`, `logs`, `swap restore`). Each opens in a pane below the
  shelf, and `Esc` returns to the shelf.

### Why it works in GPUI

- GPUI's text input path (`EntityInputHandler`, as Zed's own command palette uses) is first-class. Match highlights are
  `HighlightStyle` runs on a `StyledText`, so there's no hand-rolled painting.
- Results are a `uniform_list` of fixed 36 px rows. Fuzzy matching can use the `fuzzy` crate Zed uses, or a ~50-line scorer.
- The bar's shadow plus 1 px inner ring is one `box_shadow(vec![..])`. The underline progress is a `with_animation` on width
  that runs only while a query resolves.
- Petals are five small `div`s with asymmetric `rounded_*` corners (leaf shapes) laid out in a row. If you want them truly around the
  mark, use a `canvas` with `PathBuilder`, which GPUI supports. Either way it's cheap and static.
- The shelf's expand is a `with_animation` width interpolation on one element. `img(...).object_fit(ObjectFit::Cover)` crops the spines.
- Risk: discoverability. Mitigate it with the empty-query default view (it's a perfectly good friends list on its own), verb chips on
  every row, and `?`.

---

## Mixing & recommendation

The directions share one token struct and the same ground rules, so their parts combine well. Combinations that work:

- **Instrument rail + Prompt bar (recommended for v1).** Use the rail as the overlay's resting state, for glanceable presence and invites with
  `j/k`, and make `/` inside the rail open Prompt's command grammar in the rail's filter field. Mouse players get structure, and keyboard players get
  verbs. Use Instrument's palette and type throughout. Borrow Prompt's **petals** for squad slots, because they tie the UI to the Daisy name.
- **Slip toasts on any direction.** Opaque tear-off toasts are the most legible notification over gameplay, whatever the overlay looks like.
- **Slip's Carbon catalog as the launcher with an Instrument overlay.** This combination suits a player who wants the desktop window to feel
  personal and the in-game overlay to feel invisible.

Avoid mixing **signal colors**. Each direction is built around exactly one accent, and two accents make the UI read like a template again.

### Suggested next step

Implement `Theme` plus the Instrument rail (friends + squad + session) behind a `DAISY_THEME=instrument|slip|prompt` env
switch, with all three token sets filled in. The structural components (row, section header, toast) are shared, so you can A/B the
directions over a live Siege session in an afternoon before committing.
