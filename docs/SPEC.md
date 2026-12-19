# Grapheme UI syntax adopted 2026-12-17

Donato delegated the final choice. Every item here is Option A, adopted as written. The design record is [RFC-0007](internal/rfc/rfc-0007-graphemeui-views-v1.md) Part C.8. This file is the short spec.

Core parses, type-checks, and records the data in view IR. It does not render. `$` remains the spelling of a store-field read and of a tag binding. These constructs use bare names. `$` on a const or a theme is a compile error.

## Const and theme

```grapheme
const PAGE_MAX  = 1216
const FONT_SANS = "IBM Plex Sans"
const FONT_MONO = "IBM Plex Mono"

theme SiteTheme {
  paper:      "#f5f2ea"
  ink:        "#1f3528"
  ink_muted:  "#4f6656"
  panel:      "#171614"
  panel_well: "#1e1d1a"
  radius_sm:  2
  dark { paper: "#141a16", ink: "#ece8df" }
}

glyph LandingApp on Site theme SiteTheme {
  expose Increment
  LandingView
}

title: Text(content: "A typed workflow language...", role: "title") {
  style { font: FONT_SANS, size: 40, color: SiteTheme.ink, max: { width: 640 } }
}
shell: Column {
  style { width: fill, max: { width: PAGE_MAX }, fill: SiteTheme.paper }
}
```

A const is a scalar literal and is inlined. A theme token is a scalar literal. `dark` may only override a token the theme already declares, and the override has the same type. A theme reference is not inlined:

```json
{ "$theme": "SiteTheme", "$key": "ink" }
```

A bare key (`ink`, `paper`) resolves when exactly one theme in scope has that spelling. The spelling is the one written in the theme (`ink_muted`, not `INK_MUTED`).

## Named style

```grapheme
style NavLink {
  size: 14
  weight: medium
  color: SiteTheme.ink_muted
  decoration: none
  hover { color: SiteTheme.ink }
}

shell: Column { style { width: fill, max: { width: PAGE_MAX }, fill: SiteTheme.paper } }
for item in nav key item.label {
  Link(label: item.label, href: item.href) { style NavLink }
}
```

`style NavLink` applies the block. An inline `style { … }` on the same element overrides matching keys. Interaction states and `below` entries at the same breakpoint merge the same way.

## Responsive and flat style keys

```grapheme
view ReleaseRun on Site {
  panel: Row {
    style {
      width: fill
      align: stretch
      fill: "#171614"
      below(760) { direction: column }
    }
    source: CodeBlock(title: "release.gr", language: "grapheme", code: release_code) {
      style { width: fill }
    }
    trace: Column {
      style { width: 320, below(760) { width: fill }, fill: "#1e1d1a", padding: 18 }
    }
  }
}

view SiteFoot on Site {
  cols: Grid(columns: [1.4, 1, 1, 1]) {
    style {
      width: fill, gap: 32, padding: { x: 32 }
      below(900) { columns: [1, 1] }
      below(560) { columns: [1] }
    }
    brand: Column { }
    learn_col: Column { }
  }
}

bar: Column { style { width: fill, position: sticky, top: 0, fill: "#f5f2ea" } }
links: Row  { style { gap: 24, wrap: true } }

menu: Row { style { visible: false, below(720) { visible: true } } }
desktop: Row { style { visible: true, below(720) { visible: false } } }
```

`below(px)` takes an integer greater than 0. Its body is style keys, not another `below`. `visible` is a bool. `below(720) { visible: true }` overrides a `visible: false` on the same style, and the other way around. The key is data on the style object (`"visible": true` or `"visible": false`). A named `style Name` carries it the same way; an inline `style { … }` overrides it.

```grapheme
title: Text(content: "A typed workflow language...", role: "title") {
  style {
    font: "IBM Plex Sans"
    size: 40
    line_height: 1.15
    letter_spacing: -0.02
    color: "#1f3528"
    max: { width: 640 }
  }
}

eyebrow: Text(content: "Fails closed", role: "overline") {
  style { letter_spacing: 0.06, transform: uppercase, color: "#4f6656" }
}

play: Link(label: "Open the playground", href: "https://grapheme-lang.org/playground") {
  style {
    padding: { x: 18, y: 11 }
    radius: 2
    border: { width: 1, color: "#1f3528" }
    decoration: none
    fill: "#1f3528"
    color: "#f5f2ea"
  }
}

result: Text(content: final_json, role: "code") { style { font: "IBM Plex Mono", whitespace: pre } }
fine:   Text(content: "v0.7 ...", role: "caption") { style { color: "#1f3528", opacity: 0.8 } }
main:   Column { style { width: fill, max: { width: 1216 }, margin: { x: auto } } }
```

| Key | Checked as |
| --- | --- |
| `font` | string |
| `line_height` | float ratio or int px, both > 0. Absent when omitted; auto-scale is the renderer's |
| `letter_spacing` | finite em ratio, negative allowed |
| `transform` | `uppercase`, `lowercase`, `capitalize`, `none` |
| `radius` | int px >= 0 |
| `border` | `{ width, color }`, both required |
| `decoration` | `none`, `underline` |
| `whitespace` | `normal`, `pre`, `pre_wrap`, `nowrap` |
| `opacity` | number from 0 through 1 |
| `margin` | same shape as `padding`; `x: auto` becomes left and right `"auto"` |
| `position` | `static`, `sticky` |
| `top` | int px |
| `wrap` | bool |
| `visible` | `true` or `false`. Absent when omitted. `below(px)` may set the other bool |
| `columns` | non-empty list of fr shares >= 0 |
| `direction` | `row`, `column` |

## Lengths

A length is a bare number (px), `Npx`, or `N` with unit `rem`, `em`, `vw`, `vh`, or `ch`. `clamp(a, b, c)` takes three lengths. `min(a, b, …)` and `max(a, b, …)` take two or more. Calls nest. `+` and `-` combine lengths, including inside those calls, and associate to the left: `1rem + 2vw - 1px` is `(1rem + 2vw) - 1px`. A bare number and `Npx` are the same px value. A sum written with no units, such as `4 + 4`, stays a number expression.

`width`, `height`, `min`, `max`, `padding`, `margin`, `gap`, `size`, `radius`, `border.width`, and `top` accept these lengths. `radius`, `border.width`, and `top` still require an integer when the value is px. `top` may be negative. `line_height` stays a ratio or an integer px length (`20px` is `20`). `letter_spacing` stays a bare em ratio.

```grapheme
shell: Column {
  style {
    width: fill
    max: { width: 60ch }
    padding: { x: clamp(1rem, 4vw, 3rem), top: clamp(2.5rem, 7vh, 4.5rem) }
  }
}
title: Text(content: "A typed workflow language...") {
  style { size: clamp(1.7rem, 2.6vw + 0.6rem, 2.4rem) }
}
```

Bare px stays a JSON number. Any other length is `{ "$length": … }`:

```json
{ "$length": { "value": 60, "unit": "ch" } }
{ "$length": { "op": "clamp", "args": [
  { "$length": { "value": 1, "unit": "rem" } },
  { "$length": { "value": 4, "unit": "vw" } },
  { "$length": { "value": 3, "unit": "rem" } }
] } }
```

`op` is `clamp`, `min`, `max`, `add`, or `sub`. `unit` is `rem`, `em`, `vw`, `vh`, or `ch`. A px length inside any of those is a JSON number. `2.6vw + 0.6rem` is `{ "$length": { "op": "add", "args": […vw, …rem] } }`. Core records that data. It does not resolve it to pixels.

`Grid` and `Link` are grapheme-ui catalog elements, not compiler builtins. Core records `columns` as style data. A host catalog that sets `Link` `children: true` is what makes the rich form type-check; `label` as the accessible name of that form is grapheme-ui's reading of the prop.

## View parameters and slots

```grapheme
view LinkList(heading: String, items: [LinkItem]) {
  col: Column {
    style { width: fill, gap: 8, align: stretch }
    title: Text(content: heading, role: "overline") { style { color: SiteTheme.ink_muted } }
    for item in items key item.label {
      Link(label: item.label, href: item.href) {
        style { size: 14, weight: medium, color: SiteTheme.ink_muted, hover { color: SiteTheme.ink } }
      }
    }
  }
}

view PageSection(eyebrow: String = "") {
  slot body
  section: Column {
    style { width: fill, padding: { top: 48, bottom: 72 }, gap: 20 }
    rule: Divider
    if eyebrow != "" {
      label: Text(content: eyebrow, role: "overline") { style { color: SiteTheme.ink_muted } }
    }
    body
  }
}

learn_col: LinkList(heading: "LEARN", items: learn)
tools_col: LinkList(heading: "USE",   items: tools)

refusal: PageSection(eyebrow: "FAILS CLOSED") {
  body: Row { }
}
```

`on Store` is optional. `LinkItem` is a declared struct. A parameter default is a literal or a const. A slot is placed by its bare name and must be placed once. Every call fills every slot with a child of that name. The hole is `{ "$slot": "body" }`. The filler carries `"$fills": "body"`.

`for` still accepts `$item`. A bare `item` is the same binding.

## Link

The short form stays a catalog call. The rich form is the same call with children, which type-checks only when the loaded catalog sets `children: true`. Core does not invent an `aria-label` prop; grapheme-ui reads `label` as the accessible name when children are present.

```grapheme
docs: Link(label: "Quickstart ->", href: "https://grapheme-lang.org/docs/quickstart") {
  style { size: 14, weight: medium, color: "#1f3528" }
}

brand: Link(href: "https://grapheme-lang.org/", label: "grapheme home") {
  style { decoration: none }
  row: Row {
    style { gap: 9, align: center }
    mark: Stack {
      style { width: 24, height: 24, fill: "#1f3528", radius: 2 }
      sigil: Text(content: "|>", role: "code") { style { size: 11, color: "#f5f2ea" } }
    }
    name: Text(content: "grapheme", role: "label") {
      style { size: 16, weight: semibold, color: "#1f3528" }
    }
  }
}
```
