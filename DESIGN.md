# Seer design principles

Seer is a desktop app for looking at, pruning and tidying media files. It is
drawn with GPUI, so nothing is native by default and nothing has to be: Seer
has one look of its own on every OS. The OS supplies behaviour and the parts
it draws itself; everything else comes from `theme` and `ui`.

Numbers marked (m) were measured from AppKit on macOS 27.2. Platform values
come from each vendor's guidelines (see Platforms). The rest are Seer's.

## Principles

1. **Seer has one look.** The OS supplies behaviour, window controls, the menu
   bar (on the Mac), file dialogs, the UI font, the accent colour, the
   scroll-bar preference and reduced motion. Everything else comes from
   `theme`, the same on the Mac, Windows and Linux, including context menus,
   which are Seer's overlays. When a decision is not
   covered here: do what a careful user of that OS expects the key or gesture
   to do, and draw it the Seer way. Finder remains the reference for file
   *behaviour* on the Mac (selection, rename, keys), not for appearance.
2. **Content first, chrome quiet.** Files and their data are the interface.
   Chrome is neutral grey on four surfaces. Colour is reserved for selection,
   the default action, focus, status, and two fixed data hues used only for
   media data. Codecs and stream types are plain text, never badges.
3. **Seer's signature.** The dense media table with two-tone media cells, the
   bit-rate trace, and the video and audio hues. Build these up; never sand
   them off.
4. **Dense and calm.** This is a pro tool. 13pt body, 24pt rows, 11pt
   inspector. Hierarchy comes from three clear levels (title, body, meta),
   weight and tone, not from size alone.
5. **Keyboard-complete.** Everything can be done from the keyboard with the
   shortcuts each OS taught. Every toolbar button is also a menu command and
   names its shortcut in its tooltip.
6. **Never block.** No file, probe or database call on the main thread. Lists
   are virtualised. Long work is a background job that can be cancelled, and
   the app stays usable while it runs.
7. **One component per job.** One list row, one inspector field, one button,
   one sheet, one empty state. If a new screen needs a variant, change the
   component or use it as is. No one-off styling at call sites; all values
   come from `theme`, all controls from `ui`.
8. **Honest state.** Progress is determinate when it can be. Errors appear
   next to what failed, in plain words, with what to do next. Finished work
   says so briefly. No toasts, no alert storms. Empty states say what the pane
   is for and offer the next step.
9. **Reversible by default.** Delete means Move to Trash. Operations that
   rewrite files write to a temporary file and swap, and can be undone where
   the OS allows.
10. **It remembers.** Window frame, pane widths, sort order, last folder and
    selected inspector tab are restored.

## Window

- Three panes: sidebar (places), content (file list), inspector (details).
  Sidebar and inspector collapse; the content pane never does.
- Titlebar: height and insets from `platform::chrome()` (40pt on the Mac).
  Leading cluster, right after the window controls and fixed there whether or
  not the sidebar is open: sidebar toggle, back, forward. Then the
  breadcrumb (`ui::Breadcrumb`): the current folder as a title, before it
  its parent in secondary, and earlier ancestors always folded into a "…"
  menu button ("Parent folders", 28pt, nearest first). The parent folds too
  when there is no room for it. A parent is capped at 140pt and the current
  folder at the room left, both truncated in the middle with the full name
  in a tooltip. Home shows as its name. Trailing: search, a labelled "Tools"
  menu button (icon only, with a tooltip, when narrow), inspector toggle.
  **Tools names every tool in one place** (`Workspace::tools_menu`,
  `ui::MenuButton::labelled`): Rename Files…, Clean Up…, Re-encode…, then
  Analyse Bit Rate and Show Activity, then Settings… and Seer Guide, each
  with its shortcut and disabled when it cannot run.
- **Lens bar** (`workspace/lens.rs`, `size::LENS_BAR` 36pt, over the list
  only, hairline below). One segmented control (`ui::counted_tabs`, 380pt):
  Files, Names, Streams, Re-encode. Files is the list. Each of the others
  puts its tool where the list was (Clean Up's File Names and Streams,
  and Re-encode) on the folder shown; the titlebar and sidebar stay. Beside
  a tool's name, in secondary, is how many of the videos listed here it
  would change, from the same counts as Suggestions; none shows no number.
  The Tools menu, the shortcuts and a row's menu arrive at the same lens;
  a row's menu on a folder goes to that folder first, so the breadcrumb
  always names what the tool reads. Escape, the footer's Cancel or Done,
  and Files give the list back. So does going to another folder: a tool
  reads everything below its folder, and a click in the sidebar must not
  start that on a whole disk. A tool lens needs `size::LENS_COMFORT`
  (960pt): the inspector narrows to leave that, and hides when it cannot
  (`fit_lens`), and returns with the list; while it is out its titlebar
  toggle stays filled, is disabled, and says "Inspector returns with
  Files". A tool has no status bar, so the activity trigger moves to the
  trailing end of the lens bar while one is docked, opening downwards. A
  lens footer has no Cancel before anything is applied (Files and Escape
  leave); Cancel is only for a scan in progress, and Done follows work.
  A device has no tool lenses.
- Search yields before the folder title does: 180pt, then 144pt when the
  titlebar is tight, then a 28pt search button that expands into the field
  on click or Find. Its placeholder names the folder ("Search Movies"), in
  `secondary_label`. It is disabled in a folder with no items.
  While it filters, the status bar says "2 matches" ("2 matches · 1
  selected").
- 48pt of bare titlebar (`size::DRAG_MIN`, `Chrome::drag_min`) is always
  kept for dragging the window; the breadcrumb gives up room first.
- The titlebar over a pane is that pane's: the sidebar's width of it is
  `surface_window`, and while the inspector is open its width is
  `surface_raised` with its divider running to the top.
- On desktops without a global menu bar, a "Main Menu" icon button
  (`ui::MenuButton` filled by `ui::command_menu_with`) holds every command,
  then About Seer; see Platforms for its place. F10, or Alt pressed and
  released on its own, opens it (`ui::open_menu`); its tooltip never shows
  while it is open.
- Sidebar 200pt default, 160 to 320. Inspector 300pt default, 260 to 420.
  Content minimum 320pt. Window minimum 760 x 440.
- Adaptive panes: effective widths are computed from the window width in one
  place, without changing the saved preference. The list always keeps Name
  plus the folder's primary media column (Video, or Audio in an audio
  folder), Duration and Size: at 760pt with the inspector open all four
  show. **Panes yield for the fifth column**: before the list settles for
  four columns, the inspector and then the sidebar narrow toward their
  minimums (saved widths are kept) to give the list the width of the
  folder's five (`browser::list_comfort`): Name at 200pt plus Video, Audio,
  Duration and Size in a mixed folder (648pt); Audio, Duration, Size and
  Date Modified in a folder of audio (692pt), so at the default window the
  inspector gives 14pt and the dates show. **Places stays docked while the
  essentials fit**: when the list cannot have four columns beside a 200pt
  Name either, both panes keep their narrowest widths as long as the list
  keeps the essentials with Name at its floor (`browser::list_essential`,
  499pt), so at 940pt the sidebar stays beside the inspector and the list
  shows four columns (S4-4; the sidebar beats the fifth column). Narrower
  than that (935pt on the Mac) the sidebar leaves its dock; the inspector
  stays. The sidebar button then opens Places as an overlay panel over the
  list (`surface_overlay`, its shadow; Escape, a click elsewhere or choosing
  a place closes it) instead of evicting the inspector. Both dock again when
  the window widens. A floating Places panel is only as tall as its
  content, up to the window, and scrolls past that.
- **Places and the keyboard.** Places is one tab stop: the current place
  (the lit one), or the place the arrows last moved to. Up and Down (Home
  and End) move between places across Favourites, Locations and Devices;
  Return opens one; Tab from a disk's row reaches its eject button; the
  context-menu key opens the row's menu. Opening the floating panel puts
  the keyboard on the current place; Escape returns it to where it was.
  When the panel docks (the window widened) focus stays on the same place
  in the docked sidebar; when a docked sidebar goes (the window narrowed,
  or it was hidden) focus goes to the list.
- Dividers are 1pt hairlines with an 8pt invisible drag zone and the resize
  cursor. Double-click resets the width.
- A 24pt status bar at the bottom of the content pane: the count or selection
  summary at the leading edge, running or just-finished work at the trailing
  edge. Never the path.
- When the window is not key: selection turns grey, titlebar controls dim to
  50%.

## Surfaces

Four surfaces, back to front. In dark, each step is lighter than the one
behind it; an overlay is always lighter than what it floats over.

| Token | Light | Dark | Used for |
|---|---|---|---|
| `surface_window` | #F2F2F0 | #161617 | Sidebar and the titlebar strip above it. 94% over the window blur on the Mac, opaque elsewhere |
| `surface_content` | #FFFFFF | #1C1C1E | File list and the titlebar over it |
| `surface_raised` | #F7F7F5 | #232326 | Inspector, table header, status bar, segmented track |
| `surface_overlay` | #FFFFFF | #2B2B2F | Popovers, sheets, tooltips, menus Seer draws. Always with `border_overlay` (ink 10%) and the overlay shadow |
| `scrim` | black 22% | black 45% | Over the whole window behind a sheet |
| `alternate_row` | #F5F5F4 | #222224 | Every other list row. Stripes end with the data: the empty area below the last row is plain `surface_content` |

## Type

The host's UI font everywhere: the system font on the Mac, Segoe UI
Variable on Windows, Adwaita Sans then Cantarell on GNOME
(`platform::Chrome::fonts`). `theme::apply` takes the first one installed
(`Theme::font`, `theme::font`) and falls back to the system font, so a
family that is missing never leaves text unset. Measured text
(`ui::text_width`, through `theme::font_in_use`), sheets and tooltips use
that same resolved family, so what is measured is what is drawn. Monospaced digits for every
number. Real typography: "—" not "--", "…" not "...", one space either side
of "·". British spelling.

Sizes follow the OS's own type scale (`platform::TypeScale`): the table
below is the Mac's; Windows and GNOME set Title at 16 / 22 and Body, Small
and Caption at 14 / 12 / 11 on 20 / 16 / 14 lines, in 28pt list rows,
32pt sidebar rows and 24pt Small buttons. Title stays at least two points
above Body on every OS (a test holds it), so a pane title never reads as
body text set one point larger. `theme::text` and
`size::ROW` are constants of the build target, so they apply to a real
Windows or Linux build; the `SEER_PLATFORM` simulation on the Mac keeps the
Mac's scale and font (see Platforms).

| Role | Token | Size / line | Weight | Used for |
|---|---|---|---|---|
| Display | `text::DISPLAY` | 20 / 24 | Semibold | Empty-state titles in the main pane only |
| Title | `text::TITLE` | 15 / 20 (16 / 22 where Body is 14) | Semibold | Current folder in the titlebar, file name in the inspector header, sheet titles |
| Body | `text::BODY` | 13 / 16 | Regular | List rows, menus, Regular buttons, breadcrumb parents |
| Small | `text::SMALL` | 11 / 14 | Regular | Inspector values and labels, table headers, status bar, Small buttons |
| Section header | `text::SMALL` | 11 / 14 | Semibold, `label` | Sidebar and inspector group names |
| Caption | `text::CAPTION` | 10 / 13 | Regular | Chart axes |

Nothing is smaller than 10pt or larger than 20pt.

## Colour

All colours are semantic tokens in `theme`, resolved for light and dark and
re-resolved when the system changes. gpui-kit's own colours (search and
rename fields, popovers, menus) are mapped from these by `theme::apply`.

**Contrast floor.** Text that carries information meets 4.5:1 on its surface
in both appearances, including alternate rows and selection. Non-text marks
that must be seen (the focus ring) meet 3:1 against every surface next to
them. Unit tests in `theme.rs` hold this.

**Text inks are opaque.** `label`, `secondary_label` and `tertiary_label`
are greys resolved over `surface_content` (`theme::text_inks`), not
translucent black or white. GPUI keeps a text run's base alpha when another
run highlights part of it, so translucent inks drew two-tone cells in one
tone. A test proves the two tones resolve to two colours.

| Token | Light | Dark | Used for |
|---|---|---|---|
| `label` | #262626 (black 85% over white) | #E1E1E2 (white 87% over content) | Names, values, titles, section headers |
| `secondary_label` | #666666 (60%) | #A9A9AA (62%) | Field labels, metadata, hints, empty-state detail, status text, "Waiting" |
| `tertiary_label` | #9E9E9E (38%) | #6E6E6F (36%) | Disabled labels and glyphs (at full strength). Never information, never a mark that must be seen (empty-state glyphs are `secondary_label`). Placeholders are `secondary_label`: "Search Movies" says what the field acts on |
| `separator` | black 8% | white 9% | Hairlines between panes and groups |
| `border` | black 13% | white 14% | Around controls |
| `fill`, `fill_hover`, `fill_pressed`, `fill_on` | black 5 / 6 / 10 / 9% | white 8 / 10 / 16 / 14% | Borderless controls, tracks, on-state toggles and on-state Secondary buttons, in both appearances. A segment's hover is half of `fill_hover`, so it never reads as a second chosen segment |
| `control` | #FFFFFF | white 9% | Secondary and Destructive buttons, unchecked checkbox |
| `selection` | system selection colour, lightness tuned for contrast | same | Focused selection |
| `selection_inactive` | #DCDCDC | #464646 | Unfocused selection |
| `on_selection`, `on_selection_secondary` | white or near-black, per fill, opaque | same | Text on selection; both ≥ 4.5:1 |
| `primary`, `on_primary` | accent (lightness tuned), or #262626 when the accent is grey | accent, or #E8E8E8 when grey | The default button, checked checkboxes, progress |
| `focus_ring` | accent, darkened until 3:1 on every surface | accent, lightened until 3:1 | Keyboard focus, 2pt outside the control. Opaque, so a Graphite accent still shows (`theme::ring_on`) |
| `text_selection` | accent 28% | accent 40% | Selected text in a field; softer than the ring on purpose |
| `red`, `orange`, `green` | #D70015, #B25000, #1E7F37 | #FF6961, #FFA142, #4CD964 | Status: failed, warning, done. Always with words |
| `destructive` | `red` | `red`, lightened until 4.5:1 | A Destructive button's label, readable on the button's own fill and its hover (`theme::readable_on`) |
| `data_video` | #0E756E | #3FB8AF | Video series, share bar and stream mark |
| `data_audio` | #A86B0B | #E0A33E | Audio share bar and stream mark |
| `code_keyword`, `code_string`, `code_comment`, `code_number`, `code_function`, `code_type` | #9B2393, #C41A16, #5D6C79, #1C00CF, #326D74, #0B4F79 | #FF7AB2, #FC6A5D, #8A99A6, #D9C97C, #67B7A4, #5DD8FF | Syntax colours in a text preview, Xcode's, each settled to 4.5:1 on `surface_content` (`theme::readable_on`). Constants and Markdown headings share keyword's ink, so a file reads in six colours, not twelve |

Selection and primary foregrounds are resolved against the actual fill
(`theme::ink_on`): white is preferred; if neither white nor near-black reads
at 5.6:1, the fill's lightness moves (`theme::legible_fill`) while its hue
stays the system's. So a Graphite accent still gives readable selection and
a primary button that outranks a Secondary one.

The accent is for selection, the primary button, focus rings and on-state
toggles only. Media data uses the two data hues, never the accent, so the
chart is not grey on grey when the accent is Graphite.

## Metrics

- Grid: 4pt. Related controls 8pt apart, groups 16pt. Pane padding 12pt. Row
  inset 8pt. Sheet margin 20pt.
- List row 24pt (m). Table header 28pt (m). Sidebar row 28pt. Inspector row
  20pt.
- Table columns: 16pt apart, 24pt before a left-aligned column that follows a
  numeric one. Widths are tokens: Video 112, Audio 104, Duration 64, Size
  72, Date Modified 148 (`size::COLUMN_VIDEO`, `COLUMN_AUDIO`,
  `COLUMN_DURATION`, `COLUMN_SIZE`, `COLUMN_MODIFIED`). Name is as wide as
  the widest visible name plus 24pt (`size::NAME_PADDING`), clamped to
  200–440pt; slack goes after the last column. **Name yields first**: as
  the list narrows Name shrinks to its 200pt minimum (truncating in the
  middle) before any column drops. Only then do columns drop, in this
  order: Date Modified, Audio (beside Video), Duration, the primary media
  column; Size is the last to go. To keep Size, the primary media column
  and Duration, Name may go below 200pt, down to what the narrowest list
  leaves (171pt at 760pt with a 260pt inspector). At the default 1180pt
  window with both panes open, Name, Video, Audio, Duration and Size all
  show whatever the longest name. At 760pt the four essentials (Name, the
  primary media column, Duration, Size) show **under every sort**: when the
  sorted column cannot fit, its header folds and the list still says how
  it is sorted ("Sorted by Audio ↓"), and View → Sort by… keeps its
  checkmark. An audio-only folder never shows Video; opening one while
  sorted by Video falls back visibly to a sort it can show, never to a
  hidden one.
- Clean Up's table: Year 40, Streams 56 and Changes 132 are fixed
  (`size::CLEANUP_YEAR`, `CLEANUP_STREAMS`, `CLEANUP_CHANGES`); the rest
  is shared out in twelve parts to Name (three and a half), Video (two
  and a half), Audio and Subtitles
  (three each), Name never under 96pt (`CLEANUP_NAME_MIN`). A stream's
  Rename and Remove marks each take 80pt (`CLEANUP_MARK`), so they line
  up down the table. Its rule switches are 232pt for three choices and
  176pt for two (`MODE_SWITCH`, `MODE_SWITCH_SMALL`).
- Radius scale: 4 inline (checkbox, segment, crumb), 6 control (buttons,
  fields, selection, tooltips), 10 card (popovers, menus), 14 overlay
  (sheets). No radius literals. Menus share the card corner with
  popovers: gpui-kit draws a menu's outside with its one `radius`, which
  `theme::apply` sets to `RADIUS_CARD`; the kit caps a menu item's
  highlight at 8pt inside it. Fields take the control radius back in
  `ui::text_field`.
- Hairlines are 1pt (`size::HAIRLINE`), never half.
- Buttons: Small 22pt with 11pt text (inspector, popovers, side-pane
  empty states; 24pt where Small text is 12pt); Regular 28pt with 13pt text
  (titlebar, sheet footers, and the recovery action of a main-pane empty
  state: Clear Search, Open Folder…, Show Hidden Files, under a 20pt
  Display title). Icon buttons are
  28 x 28 with a 16pt glyph; small ones 22 x 22 with a 12pt glyph.
  Segmented track 24pt.
- Selection is an inset rounded rectangle: 8pt side inset, 6pt radius.
  Adjacent selected rows draw as one block: only a run's outer corners are
  round, and no stripe shows through.
- Icons are 16pt in rows, stroked, in `secondary_label` (`label` when on).
- **File glyphs are Seer's** (`ui::kind_glyph`, `ui::Glyph`). Every file
  list row leads with one 16pt glyph from one family: a stroked document
  with a folded corner (a folder silhouette for folders), 1pt stroke on
  half points, with a small inner mark for its kind: a play triangle
  (video), a wave (audio), lines (text), two centred caption lines
  (subtitles), a frame (images), nothing (other files). The outline is
  `secondary_label`; a video's mark is `data_video` and an audio file's
  `data_audio`, so the first thing on a row shares the media columns'
  two hues; every other mark is neutral. On a selected row the whole
  glyph takes the row's on-selection ink (`ui::kind_glyph_in` with
  `on_selection` or `on_selection_inactive`). Every glyph reaches 3:1
  against plain, striped, hovered and selected rows in both appearances
  and in any accent (a test holds it). The system's file icons appear in
  one place only, the inspector header for a selected *file*, where the
  icon is that file's own. A folder there takes Seer's folder glyph at
  32pt (`ui::kind_glyph_large`, the chart's 1.5pt stroke) and a disk the
  sidebar's drive glyph, both in `secondary_label`: the system's folder
  and volume icons differ per OS and the volume's was 1.2:1 in light
  (F4-1). The list therefore looks the same on every OS.
- Empty-state glyphs are 28pt tall in `secondary_label` (3:1 or more, like
  the trace: a mark to be seen, never the disabled ink). **Seer's mark** is
  a small bit-rate trace over a baseline (`ui::trace_glyph`, 40 x 28, the
  chart's 1.5pt stroke): the trace in `secondary_label` (3:1 or more on
  every surface; it is a mark, never styled as disabled), the baseline a
  `separator` rule that recedes. It appears above an empty folder and "No
  matches", on the Bit Rate tab before analysis (what is about to appear),
  and in the About sheet beside the name. States about something else (a
  copy arriving, an error) keep an icon.
- Inspector fields (`ui::field_with_rail`): one grammar for every row: label 72pt
  (58pt while the inspector is narrower than 280pt), left-aligned, in
  `secondary_label`; value in `label`.
- Bars: progress 4pt in `primary`; stream-share 6pt in the data hues, never
  thinner than 2pt when non-zero. The folder bar is one 6pt segment per
  file, sized by bytes, in its kind's hue (`data_video`, `data_audio`,
  neutral), a hairline apart; files too small for a 2pt segment share one
  neutral "others" segment at the end. Hovering a segment names the file
  and its size.
- Sheets: width `min(640, window − 48)`, height to content up to 560, then
  the body scrolls. A sheet with no body is compact: 420 wide.
- Menus Seer draws (context menus, the Main Menu, Parent folders): 13/16
  text, 24pt items, a 4pt inset between the edge and the highlight, a 10pt
  outside corner, `surface_overlay` with a hairline ring in ink 10% (the
  same as `border_overlay`) and a shadow. The kit puts 2pt between items,
  so they sit on a 26pt pitch; it has no setting for that gap. Shortcut
  hints at the trailing edge in `secondary_label` with tabular figures;
  checkmarks for toggles and the current sort. gpui-kit sizes in rems, so
  `theme::apply` sets its rem to `text::KIT_REM` (`BODY` / 0.875): the
  kit's body text is then `BODY` and its small text `SMALL`.
- Other sizes with a token: titlebar search 180 / 144pt, crumb 140pt, drag
  strip 48pt, transfer label and bar 440 / 64pt, chart height 168pt with a
  1.5pt stroke and 3pt dash, legend swatch 8pt, inspector header icon 32pt,
  trace glyph 40pt. Views never keep size constants of their own.

## Components

All in `ui.rs`; see its doc comments for signatures.

- **Button.** Variants Primary, Secondary (raised fill and a 1pt border),
  Ghost, Destructive (`destructive` text on the Secondary fill, 4.5:1 in
  both appearances). Exactly one Primary per surface. Hover and pressed
  fills; a focus ring when focused from the keyboard; Return or Space
  presses it. A Secondary button that is on (the choice in effect) takes
  `fill_on` with its usual border in both appearances, so it never reads
  as focused. Disabled: the Secondary shape with its fill at 40%, the label
  in `tertiary_label` at full strength, no handler. Opacity is for fills
  only, never for text or glyphs.
- **IconButton.** Borderless; hover fill; an on state for toggles whose pane
  is open (`pressed`, which also reports it to assistive technology);
  always a tooltip with the command's name and shortcut. Its accessible
  name is the tooltip's, or a steady one where the tooltip changes with
  the state ("Sidebar" for "Show Sidebar" and "Hide Sidebar"). Disabled:
  the glyph in `tertiary_label`. Inside a group with one roving stop (a
  disk's eject button) it is a tab stop only while its row is.
- **MenuButton.** An IconButton that opens a menu (a glyph or one text
  character such as "…"); Return or Space opens it, and `ui::open_menu`
  opens it from a key without focusing it, so Escape returns focus to
  where it was (the search field, the list), not to the button; its
  tooltip is its name, never shown while its menu is open, and its
  accessible name stays, with whether its menu is expanded. `ui::menu_item` builds an item in
  Seer's type with the command's shortcut; `ui::command_menu_with` fills a
  menu from the command table in `actions.rs`, the same table the Mac menu
  bar is built from (`actions::menu_bar`), with enabled and checked states
  from an `actions::Availability`.
- **Text field.** `ui::text_field`: the kit's field in the control radius.
  While it has focus its border takes the opaque `focus_ring` and Seer's
  2pt ring sits outside it, as on buttons (the kit's own translucent ring
  is off).
- **Tooltips** appear after 600ms on the overlay surface. Every icon-only
  control has one. A Button's, IconButton's or MenuButton's tooltip opens
  `GAP_SMALL` below its control when the control is in the upper half of
  the window (the titlebar), centred under it and kept `GAP_SMALL` inside
  the window, so it never covers the control or its neighbours in the
  row; lower down it keeps GPUI's placement by the pointer, flipped above
  near the bottom edge.
- **Checkbox.** Square, 14pt, for independent choices (stream removal,
  Clean Up's Rename and Remove marks). It always has an accessible label in words (a debug
  build asserts it): a stream's says which track it removes ("Remove Audio
  2, AAC, Tamil", the number among tracks of its kind, its language and
  title) and, while checked, "Will be removed". The whole row is the mouse target; the box alone takes
  keyboard focus, and the focus ring is drawn around the 14pt mark only
  (2pt outside it, `RADIUS_INLINE`), never around a long label. Space
  toggles it; Return does not (in a sheet, Return belongs to the focused
  button). Up and Down move to the previous and next checkbox (a sheet's
  review rows) and stop at the first and last. A ring means "choose
  one"; Seer has no radio groups outside `segmented`.
- **Segmented control** (`ui::segmented`, and `ui::tabs` for the
  inspector's tabs): one tab stop, the chosen segment; Left and Right
  choose the neighbouring segment and move focus with it.
- **Field**, **section header**, **progress bar**, **share bar**,
  **breadcrumb**: one each.
- **Accessibility.** The pinned GPUI exposes an AccessKit tree
  (`role`, `aria_label`, `aria_description`, `aria_toggled`,
  `aria_selected`, `aria_expanded`, `aria_position_in_set`,
  `aria_active_descendant`, `aria_value`, …), and every shared control
  uses it, so no control is unnamed:
  - Button, IconButton and MenuButton are buttons named by their label,
    with their shortcut; a toggle reports on or off, a menu button whether
    its menu is open; a disabled one says why (its tooltip) or
    "Unavailable". The stand-in caption buttons are named too.
  - A Checkbox is a checkbox with its checked state, its required
    `accessible_label` and an optional description (Clean Up's Rename passes the
    track, the old and new name and the reason; a Remove the track and
    "Will be removed").
  - `segmented` is a radio group of radio buttons with their checked
    state, `tabs` a tab list of tabs with the selected one, each with its
    label and position.
  - A Sheet is a dialog named by its title, its status line as the
    description; the floating Places panel is a dialog named "Places".
  - The breadcrumb is a navigation landmark ("Location") of links, the
    current folder a heading.
  - The file list is a list box named by its folder ("Files in Movies").
    Each row is an option identified by its path, named by the file's full
    name, with its position, whether it is selected, and each visible
    column with its value as its description ("Video 1080p H.264, Size
    459 MB"). The list keeps one keyboard stop; the lead row is its active
    descendant, so assistive technology follows the arrow keys and a
    re-sort without the rows taking focus.
  - Each Places group is a list box of places, the current one selected.
  - Views name what only they know (the chart's current time and rate).

  What VoiceOver actually announces has not been verified on this Mac;
  GPUI only builds the tree while an assistive client is attached.
- **Empty state.** Glyph, title, detail, action. Main pane: 28pt glyph
  (Seer's trace glyph for an empty folder and for no matches,
  `EmptyState::trace`), Display title, secondary detail, an optional
  button (Open Folder…, Show Hidden Files, Clear Search) in the Regular
  size, a full-size target under the Display title; an icon glyph is in
  `secondary_label`. Side panes: a
  short top-aligned prompt; the inspector's empty-folder prompt keeps the
  folder summary's header (icon, name). Never two equal-weight empty
  messages side by side.
- **Sheet.** Overlay surface and radius over a scrim covering the whole
  window. Title and one status line; body; footer with a note at the leading
  edge and buttons at the trailing edge, one Primary. With no body it is
  compact: 420 wide, no separator, no footer band, the buttons under the
  status line. The keyboard stays inside it: Tab and Shift-Tab cycle its
  controls (the kit's focus trap). It opens with focus on its first control
  and moves focus there again when its content is replaced. A sheet that
  fills the window takes the focus itself when the focused control goes
  away (a row scrolled out of a table), so its keys keep working. A focused button
  takes Return and Space itself, so a sheet with a body applies a change
  only from its focused Fix button, never from Return elsewhere; a
  checkbox takes Space only. A compact sheet's default (Done) also runs on
  Return when the sheet itself holds focus. Escape and the default button
  close it; focus returns to where it was (the list, a menu's trigger).
  Assistive technology reads it as a dialog named by its title.
- **Preview sheet.** Quick Look is a sheet that fills the window
  (`Sheet::fill`): up to `SHEET_FILL_MAX` wide, a gutter's inset from every
  edge, its body edge to edge with no scroll of its own, because each body
  scrolls itself. It keeps focus on itself, not its first control, so the
  arrows still move through the list beneath. Title is the file's name; the
  status line is kind, then pages, lines or duration and codec, then size
  and date. One Primary, "Open with *app*" (the system's default app for
  the file), or "Open" for a folder, which opens in Seer. The footer note
  says when less than the whole file is shown. Bodies:
  - *Image:* ImageIO thumbnail at the sheet's pixel size, scaled down to
    fit, never up; an animated GIF plays.
  - *PDF:* every page, centred, `PREVIEW_PAGE_GAP` apart, drawn by Core
    Graphics at the width shown and redrawn when it changes; only the
    `PAGES_KEPT` pages nearest the scroll position stay in memory.
  - *Video and audio:* AVFoundation plays it; video frames are drawn by
    GPUI (`surface`), not a native view, so the sheet keeps its corners.
    A transport bar under it: Play/Pause, the time, a scrubber in the
    stream's data hue, the duration. Audio shows its cover art, or the
    kind glyph. A container the system can't play (Matroska, AVI) shows
    nine stills spread across it, decoded by FFmpeg, each with its time.
  - *Text and code:* the platform's monospaced face (`platform::mono_font`)
    at `text::CODE`, line numbers in a gutter as wide as the last number,
    syntax colours (`theme::code`). A long line wraps onto rows without a
    number. Above 4 MB only the start is read; above 1 MB it is not coloured.
  - *Markdown:* Rendered or Text, from a segmented control in the header;
    the choice is remembered for the session. Images resolve against the
    file's folder.
  - *Folder and anything else:* the system's icon at 128pt, with the item
    count for a folder.
- **Context menu.** Seer's, not the OS's (see Metrics, Menus). The row it
  was opened on keeps its focused selection colour while it is open. It
  opens from the keyboard too (`ui::KeyMenu`, the same builder): the
  context-menu key (Shift+F10 or the Menu key on Windows and GNOME, ⌃↩ on
  the Mac; Edit › Show Context Menu) opens the list's menu under the lead
  row's name (scrolling it into view first), the folder's menu at the top
  of the list when nothing is selected, and a place's menu under that
  place. Escape gives the keyboard back to the row. **A row's menu ends
  with the folder's tools**, named for what they would look through
  ("Clean Up “Movies”…", "Re-encode “Movies”…"): a full list has no blank
  space to right-click, so the folder menu alone can't be their only
  pointer route. With one folder selected they name that folder and run
  on it (`Browser::tool_root`), as do the commands and their shortcuts.
  A long name is cut in the middle so the menu stays narrow.
- **Popover.** Overlay surface, card radius, 12pt padding, rises above what
  it covers. Outside click and Escape dismiss; focus returns to what opened
  it.

## Behaviour

- **Selection.** Click selects on mouse-down. Cmd-click (Ctrl-click elsewhere)
  toggles. Shift-click extends from the anchor. Arrows move, Shift-arrows
  extend, Select All selects all. Typing jumps to the first match (1s
  buffer). Clicking empty space clears. Right-click on an unselected row
  targets that row.
- **No hover highlight** on list rows. Buttons, icon buttons, crumbs and
  sortable headers get a hover fill. The cursor is always the arrow, except
  the I-beam over editable text and resize cursors on dividers.
- **Keys** come from `platform::keys`, per OS. On the Mac: Cmd-Down or
  double-click opens. Cmd-Up goes to the enclosing folder. Cmd-[ and Cmd-] go
  back and forward. Return renames. Space (or Cmd-Y) is Quick Look. Cmd-Delete moves to
  Trash. Cmd-Shift-N new folder. Cmd-Shift-. toggles hidden files. Cmd-F
  search. Cmd-Opt-I inspector. Cmd-Opt-S sidebar. Cmd-R reveal in Finder.
  Cmd-B analyse bit rate. Cmd-Shift-R Rename Files (Clean Up on its
  File Names tab). Cmd-Shift-K Clean Up. Cmd-Shift-E Re-encode.
  Cmd-Shift-J shows activity. Cmd-, Settings. Cmd-? the guide (F1
  elsewhere). **A key the list binds is the field's while a name is
  edited**: Space types a space and Option-Up and Option-Down move the
  caret (their handlers propagate while `Browser::renaming`), so Quick
  Look never opens over a rename. Ctrl-Return opens the focused row's context menu
  (Shift+F10 or the Menu key elsewhere).
- **Quick Look.** Space opens a preview of the lead selected row and
  Space or Escape closes it. While it is open the arrows (and Home, End)
  move the selection under it, and it follows: the previous file's
  decoding stops, its playback stops at once, its textures are freed.
  Opening another folder closes it. Return plays or pauses, Left and Right
  skip 5 seconds; Page Up and Page Down scroll pages and text. Cmd-Down
  opens the file, as a double-click would. Nothing on a phone is read
  without copying it, so a device's file says so instead.
- **Menus.** App and Window (Mac only), File, Edit, View, Go, Help, from one table
  (`actions::command_menus`). Unavailable items are disabled, not hidden,
  from one `actions::Availability` (selection, clipboard, history, Clean Up
  eligibility, activity) that the Main Menu, the context menu and the
  window's action handlers all read; each command names what it
  `actions::Needs`. On the Mac, AppKit greys out a menu-bar item whose
  action has no handler, so a view registers a command's handler only
  when the command is available. Toggles and the current sort carry a
  checkmark. Edit ends with "Show Context Menu" (`ShowContextMenu`), the
  keyboard's way to what a right-click shows; it is greyed out where
  nothing focused has a menu. View lists every sort the list has, in column order (Name,
  Video, Audio, Duration, Size, Date Modified; `actions::Sort`), so a
  sort whose header has folded at a narrow width can still be seen,
  chosen and reversed from the keyboard. "About Seer" opens a compact sheet (name, version, the
  one-line description, `actions::APP`): first in the app menu on the Mac,
  last in the Main Menu elsewhere. View has "Show Activity", enabled only
  while a job runs or a receipt is retained (`Jobs::has_details`);
  dismissing the last receipt disables it. "Show Re-encode" follows it,
  enabled while a re-encode runs or this window keeps a Re-encode sheet
  that was sent to the background.
  Commands that need more input end with an ellipsis. Wording comes from
  `platform::label`; the folder chooser is "Open Folder…" in the menu and
  on the empty-folder button alike. Disclosures are sentence case ("Show 4
  technical tags"); commands are title case.
- **Tables.** Click a header to sort, again to reverse. Numeric columns are
  right-aligned, with the sort arrow on their leading side. File names
  truncate in the middle, everything else at the tail. Sizes are decimal,
  with one unit per cell. Media cells are two-tone and lead with the strong
  word, so each media column has one bright left edge: resolution class
  and channel layout in `label`, then the codec in secondary ("**1080p**
  H.264", "**Stereo** AAC", "**5.1** E-AC-3 +1"). Every header sorts, with
  a hover fill and the arrow when
  active: Video by resolution height then codec, Audio by codec then
  channels, Duration by length.
- **Blank, dash, Unreadable.** A cell is blank when its column does not
  apply to that kind of item (folders, text, images, subtitles; a folder's
  Size) and while a probe is pending. "—" in tertiary appears only on a
  probed media file that lacks that stream. A media file that could not be
  read says "Unreadable" in `orange` in its first media cell, with the
  reason in a tooltip.
- **Inspector.** Media first: under the header and tabs, duration, video and
  audio; then File details (kind, size, modified, one-line location with
  reveal and copy); then Naming; then Tags (humanised keys; container
  plumbing behind "Show 4 technical tags"). A stream row's value is the
  codec alone; profile and the rest go on its detail line. Any "a · b · c"
  run (folder header, Codecs, stream details) is packed by measuring its
  parts: a line never starts or ends with "·". A lone "Default" on a file's
  only stream of that kind is left out. Location shows two path components,
  then one, never a second ellipsis. Nothing is truncated at the default
  width.
- **Nothing selected shows the folder.** The inspector summarises the
  current folder: its name, "113 MB · 7 videos · 3 folders" (size first),
  total duration, the folder bar (one segment per file, see Metrics) with a
  legend, and the codecs ("H.264 3 · HEVC 1"). It fills in as probes
  finish. Totals say what they count: with unreadable or still-probing
  files the figure says so beside it ("0:35 · 1 unreadable", "2 of 3
  videos"), and Codecs says whether it counts streams or files. While a
  copy targets the folder the summary says "Copying 4 items here…", never
  "This folder is empty", and below it the inspector adds what the list
  cannot: the bytes so far ("1.20 GB of 6.38 GB copied", or "moved") and
  the files that have arrived ("2 of 6 files"), not the list's sentence
  again. Bytes in flight are copied, not arrived; only finished files have
  arrived. A multi-selection gets the same Codecs line and the same
  coverage wording. Every partial figure uses one definition of "read":
  successful probes; failures are counted beside it ("1 unreadable").
  While a search filters the list, the summary is labelled as the whole
  folder ("Whole folder · 11 items"). Clearing a search by any route
  (Escape, the clear button, Clear Search, deleting the text) restores the
  same finished summary, never a stuck "Reading…".
- **Inspector title.** The selected file's name wraps to a second Title
  line before it truncates, so the full name reads at 760pt; a wrapped
  metadata line is rebalanced rather than leaving one word alone.
- **Chart.** One timeline: trace, peak marker, pointer readout and time
  ticks all derive from it. The average and peak headline stays put; the
  pointer's sample has its own readout line. The chart is a focus stop with
  the focus ring: Left and Right move the readout one sample (Shift for
  larger steps), Home and End jump to the ends; pointer and keys share the
  readout. The aggregate trace is labelled "All streams"; a mixed
  aggregate is drawn so it cannot be taken for a video-only trace, which is
  `data_video`; audio-only files draw in `data_audio`.
- **Clean Up.** Two lenses, Names and Streams, docked in the list's place
  (`Sheet::docked`: no scrim, title or focus trap; rules, table, and a
  footer on the raised surface). Clean Up… opens Streams and Rename Files…
  opens Names. File Names shares the folder listing, but each tab has
  its own ticks, sort and Show filter. Only the active tab applies changes.
  **File Names** starts with the current folder. Include subfolders
  extends the review to every video below it. The table pairs each
  current name with the inspector’s offline suggestion. It starts on
  Changes, with eligible files ticked. All includes unchanged files.
  Taken names and suggestions that collide in the same folder stay
  visible and unticked. Rename 12 Files changes only file names. The job
  checks destinations again and never replaces an existing file.
  **Streams** includes subfolders. The segmented controls above the table
  remember the rules for Stream names (Leave, Standard, Remove), Subtitles (Keep
  All, English Only; the default), Duplicate tracks (Keep All, Best
  Only), and Show (All, Changes). A rule marks streams; it never hides
  what it marked. English Only keeps English and forced English
  subtitles and never removes one with no language tag; Best Only keeps
  the best of several audio tracks in one language. **The table** has
  one row per film: Name and Year (read from the file's name, else a
  "Title (Year)" folder, else a year folder), Streams, then Video, Audio
  and Subtitles, each a count and what the tracks are ("2 · 5.1 AC-3
  English · Mono AAC Tamil"), and Changes ("Rename 4 · Remove 3", "File
  name · Remove 2"). Every
  column title sorts (`ui::column_title`, as in the list); Name ascending
  is the default, a count column sorts largest first, and ties fall back
  to the name. **A row unfolds** (its chevron; the header's chevron
  unfolds all) into one line per stream, one for the file's title when
  it is flagged, and first one for the file's name when the title in its
  header would give it another ("File name · From its title",
  "anjaan.2014.mkv → Anjaan (2014).mkv"; release tags are cut from the
  title as from a file name, and a title with a web address is never
  offered). This header-based name is only ever ticked by hand, film by film.
  Each line shows its identity ("Audio 2 · Mono AAC Tamil"), the name with the old one struck
  through, an arrow and the new one, the reason in small secondary text,
  then Rename and Remove checkboxes in fixed columns. A flagged name is
  ticked; a name that is merely not the standard one is offered unticked.
  A tick or untick by hand outlasts a change of rules. **Each film with
  something marked has a tick of its own**, before its chevron, and only
  ticked films are cleaned up; the header's tick sets every listed film
  at once, so "untick all, then tick these fifteen" is two gestures and
  fifteen clicks. **Shift-click runs**: on a film's tick it sets every listed film
  from the tick last clicked to this one the same way, and on a Remove
  mark every stream of that film between the two. Marking a stream by
  hand ticks its film. An unticked
  film keeps its proposal, in secondary, and the footer counts it ("4
  more not ticked"). A film with three or more streams unfolds under a
  row of Small buttons, Mark All, Mark Subtitles (with two or more) and
  Unmark All, so the few streams to keep are unticked instead of the many
  to remove ticked; the inspector's Remove streams list starts with the
  same three. A stream marked
  for removal is struck through whole. A file keeps at least one stream:
  one with every stream marked reads "Must keep a stream" and is left
  out. Track names are written in one order everywhere: the list, Clean
  Up's proposals and the inspector agree ("Mono AAC"). **The count is
  honest**: the status names the scope ("7 videos in “Movies”, including
  subfolders · 36 streams"), a file or folder that could not be read is
  listed and named ("Couldn’t be read"), the footer says what the button
  will do ("9 names to fix and 12 streams to remove in 6 videos.
  Rewritten without re-encoding. Originals go to the Trash.") and the
  button counts the files ("Clean Up 6 Videos"). It stays disabled until
  the scan has finished. Clean Up is live: one eligibility rule,
  re-evaluated on every listing, enables the toolbar button, the command,
  the folder context menu and the Main Menu item; it is disabled in a
  folder with no videos. **Clean Up starts one job** (see Jobs), one
  rewrite per file carrying its renames, removals and new file name
  together (a file only renamed is renamed, not copied, so the footer
  says nothing of the Trash for it, and a name another file has is
  refused with that reason): the
  Changes column then shows each file's progress ("Waiting", "Rewriting…
  34%", "Cleaned up", "Not changed" with its reason) and the footer
  offers "Stop Rewrite" beside the default "Run in Background", which
  closes the sheet with the job still running. A file is read again when
  its rewrite ends, so the table shows what is now on disk and the sheet
  can be used again without reopening. Keyboard: Tab reaches the rules,
  the column titles, each disclosure and each mark; Page Up, Page Down,
  Home and End scroll the table, as do the arrows while the sheet itself
  holds focus; otherwise see Sheet.
- **Re-encode.** The one place Seer gives up quality for space, so it
  says what each file costs and saves before anything starts. One lens,
  docked in the list's place and built like Clean Up: rules, a
  table, a footer, one job. Cmd-Shift-E. **Rules** are segmented controls
  and are remembered: Resolution (Keep, 1440p, 1080p; a picture is fitted
  inside the size, never stretched and never enlarged), Encoder (Fast:
  HEVC on the Mac's hardware; Smallest: AV1 in software, about half the
  size at a third of the speed), Quality (Smaller, Balanced, Higher),
  Audio (Keep; Shrink Lossless; 7.1 to 5.1) and Show (All, Worth Doing).
  Video is always written 10-bit. **The table** has one row per video:
  Name, Year, Resolution ("4K", "1440p", "1080p"; sorted by picture
  size), Video ("HEVC 10-bit HDR"), Bit rate, Audio ("7.1 DTS-HD MA ·
  5.1 AC-3"; sorted lossless first, then by channels, then by bit rate),
  Size, After (the estimated size and what is saved) and Time (the
  estimated encode). Every column title sorts; the saving, largest
  first, is the default. Three filters narrow the list: Resolution,
  Audio Format and Channels. Each is a segmented control that
  starts at Any and offers only what the folder holds; one with a single
  thing to offer is left out. A filter hides rows, never unticks them:
  the button counts every ticked video, listed or not.
  **A row is ticked only when it is worth doing.** A file the rules would
  not change, or whose video is already at or under the bit rate it would
  be given, is listed unticked with its reason in secondary ("Already
  1440p", "Already small"); it can still be ticked by hand. **Dolby
  Vision is never re-encoded**: the new file would lose its metadata
  (the RPU), and keeping it would mean files that fewer devices play.
  The probe reads its profile and whether the metadata is really there,
  and the Video column names it ("HEVC 10-bit Dolby Vision 8.1"). Its
  row reads "Dolby Vision, skipped" and has no tick, and the tooltip
  says why. A file that keeps the Dolby Vision record but has lost the
  metadata is no Dolby Vision: it is shown and encoded as the picture
  it is, unless that picture is profile 5's, which is wrong without the
  metadata and which nothing can put right ("Dolby Vision data lost", no
  tick). The encoder refuses Dolby Vision too, so a file queued before
  is left as it was ("Not changed"). HDR10 and HLG keep their transfer, primaries and mastering
  metadata; mastering metadata that only the picture carries (as in most
  streamed files) is written into the new file's container. **Audio is
  copied unless the rule says otherwise.** Shrink Lossless writes
  lossless mono, stereo and 5.1 tracks (TrueHD, DTS-HD MA, FLAC, PCM) as
  E-AC-3, at 640 kbps for 5.1, and leaves 7.1 as it is; 7.1 to 5.1 also
  mixes lossless 7.1 down to 5.1. A lossy track is never encoded again,
  a track carrying Atmos or DTS:X is only ever copied, and so is a
  lossless track already near the size it would come to. A converted
  track keeps its language, flags and place in time, and loses a title
  that named its old format ("TrueHD 7.1"). The Audio cell's tooltip
  says which tracks would change, and what they save is in the estimate. Subtitles, chapters, attachments, tags and
  dispositions are kept. **The count is honest**: the footer reads
  "Re-encode 15 Videos" beside "Saves about 210 GB · about 18 hours",
  and both are labelled estimates until a file is done, when its row
  shows what it came to. **Where the work happens.** The original is read
  where it is; it is never copied to another disk first, since the
  encoder, not the disk, sets the pace. The new file is written to a
  working folder on the startup disk, checked, copied back beside the
  original, and only then swapped in; a removable disk is written for
  the minutes of that copy, not the hours of the encode. The working
  folder never needs more than the original's size, because an encode
  that grows to that size is stopped ("Not smaller, left as it was").
  When the startup disk hasn't that much free beyond a 10 GB reserve,
  the new file is written beside the original instead and the row says
  so before the job starts. A file is left alone when its own disk has
  no room for the new copy ("Not enough room on “Backup”"). **The
  check** before a swap: the new file opens, runs as long as the
  original to within a second, has every stream it should, and its last
  seconds decode. **Originals go to the Trash**, and on a disk with a
  Trash of its own the space comes back only when it is emptied: the
  receipt says so ("Saved 212 GB. Empty the Trash to reclaim it."). **It
  goes on without the app.** The encoding is done by a worker process of
  its own (Seer's executable, so it has Seer's access to files and
  disks), started detached from the app: quitting Seer, closing its
  window or Seer crashing leaves it running. Each run's files, how far it
  has got, how it ended and what was asked of it (pause, stop after this
  file, stop) are written to the queue's database every half second,
  and the app follows the run from there. Opened while the worker runs,
  Seer shows the re-encode where it is (status bar, popover, Show
  Re-encode) with the same controls. Opened after it ended, the status
  bar keeps its receipt ("Re-encoded 15 videos, saved 212 GB") until it
  is dismissed. **The system starts it too.** In the app bundle the
  worker is also a launch agent, registered the first time a re-encode
  starts (macOS says Seer added a background item; Login Items in System
  Settings turns it off, and Seer then starts the worker itself). launchd
  starts it at login, whenever a disk is mounted, and again after a
  crash; Seer starts it through launchd too. A worker Seer didn't ask for
  carries on only after a run that was cut off, stopped by logging out,
  or left files for a disk that is now back, never one the person
  stopped or paused, and not after two runs in a row were cut off. With
  nothing to carry on it ends at once and writes nothing. Seer, open,
  follows a run the system started, and rewrites of its own wait while
  a run goes on (they take turns through a lock both share). launchd
  holds the agent to the signature that registered it: to the team when
  Seer is team-signed (`scripts/bundle.sh` signs with a Developer ID or
  Apple Development identity when the keychain has one), so it outlives
  a rebuild, but to the one build's hash when Seer is signed ad hoc, so
  launchd kills the next build's worker each time it starts it, every
  ten seconds, each with a crash report. An ad-hoc Seer therefore has no
  agent, and takes away one an earlier build registered. A team-signed
  Seer registers it again when the system hasn't yet started this build
  as the agent, once launchd has let go of the old job and never while a
  worker runs; a registration launchd doesn't start is taken away at
  once and tried again two minutes later, three times a session at most
  (launchd's record of a newly signed app catches up after a while);
  meanwhile Seer starts the worker itself.
  **It survives being interrupted.** The queue and each file's stage
  (Waiting, Encoding, Encoded, Copying back, Swapping, Done) are written
  to SQLite, keyed by the disk's identity and the file's path. When the
  worker itself was stopped and wasn't carried on (no agent, or cut off
  twice), the next launch offers to carry on: a file that was encoding
  starts again,
  one already encoded resumes at its copy back, and a swap cut short is
  finished from whichever file is there. A file changed since it was
  queued is left alone. A file renamed or moved since it was queued,
  in Seer or in Finder, is followed: renamed in Seer, the queue and the
  sheet take up its new name at once; otherwise the worker finds it when
  it reaches it, and again before the swap, by its size and the second
  it was last changed (which a rename keeps, and a file ID on exFAT
  doesn't), in its folder, the folder above, or a folder beside. The new
  file goes in under the new name. A file still where it was but changed
  is never swapped for a look-alike elsewhere. A disk that goes away holds its files ("Waiting
  for “Backup”") while the rest carry on; they are taken up again when
  it returns. Files nobody is keeping are cleared from the working
  folder at the start of each run. **While it runs** the Mac is kept
  awake and the sheet shows only the job: the rules and filters go, and
  the table lists just the files in it, in the order they are done, with
  Name, Resolution, Size, After (the estimate; once done, "Saved 11.2
  GB") and Progress (the file in hand's own bar and percent; otherwise
  "Waiting", or how it ended: "Done in 42 min", pauses left out, "Not
  smaller", "Not changed"). None of its titles sorts. In the footer are
  the job's bar, the file it is on, how far it is and about how long is
  left, with Pause, Stop After This File (it ends once the file in hand
  is done; then it reads Carry On After This File, to take that back),
  Stop Encode (the file in hand is left as it was) and Run in
  Background. Once it ends the footer says how it went ("Re-encoded
  12 videos, saving 120 GB. 3 left to do.") beside Show All Videos, which
  goes back to the table, and Done. **Time left** starts from each file's estimate, kept in
  the queue, and after every file is done the rest are scaled by how
  long the files this run has done really took against their estimates
  (until then, by earlier runs'). The status bar says it too:
  "Re-encoding 321 videos · 4% · about 25 hours left". **Estimates
  learn.** Each file's real time is kept beside its estimate, and every
  estimate Re-encode shows (each row's Time, the footer's total) is
  scaled by how the chosen encoder's last 20 timed files kept to theirs,
  read again after every file. The speeds measured on an M4 Mac mini
  are only where it starts. Run in Background goes back to the
  list but keeps the lens as it was (rules, filters, ticks, sort, scroll):
  View › Show Re-encode, Show Videos in the activity popover, or
  Re-encode again in the same folder while the job runs brings it back.
  The activity popover has the same Pause and Stop After This File, and
  each finished file there reads "Saved 1.2 GB in 42 min". A re-encode that stopped short
  keeps what is left in its queue: its block in the popover offers Carry
  On. One re-encode runs at a time, and it takes turns with rewrites; a
  sheet opened while one runs shows it when the job has videos under
  the sheet's folder, and can start another when it ends. A sheet on a
  folder the job doesn't reach is its own: its footer says a re-encode
  is already running, and Cancel or Escape closes it without touching
  the job or the sheet kept in the background. Its receipt reads "Re-encoded 15 videos, saved 212 GB". **The
  encode gives way to everything else**: it runs on a thread of its own
  at low priority, with the decoder's, resizer's and encoder's threads
  lowered as they start (`seer_core::priority`), so an idle Mac encodes
  at full speed and a busy one stays quick. The system's own hardware
  encoder threads are left to the system.
- **Modality.** A tool on the folder (bulk rename, stream cleanup,
  re-encode) is a lens in the list's place, not a sheet: nothing is
  covered and the window still navigates. Sheets only for the small
  panels and Quick Look. Popovers for transient detail (jobs). A lens that
  starts a job is a view of it, never its owner: leaving the lens leaves
  the job running. Alerts only for destructive
  or failed actions, with verb-labelled buttons. Settings applies immediately.
- **Settings, the guide and the welcome** (`workspace/panels.rs`). Three
  small sheets, one open at a time, each closed by Escape, Return or its
  one Primary. **Settings** (Cmd-,; the app menu on the Mac, File
  elsewhere; Tools) has Appearance (System, Light, Dark; a segmented
  control, applied through the app's appearance so the theme follows) and
  Suggestions (one checkbox). Both are saved with the window's state.
  **Seer Guide** (Help; Tools) lists every tool under Look, Tidy, Shrink
  and Alongside: its name, one or two sentences on what it does, where it
  is on screen, and its shortcut from `platform::shortcut`, so the guide
  cannot name a key the app doesn't bind. **Welcome to Seer** is the same
  list under a greeting, shown once at the first launch (`Saved::welcomed`)
  and again from Help.
- **Suggestions.** With nothing selected and Suggestions on, the folder
  summary has a Suggestions section: up to three lines, each a count from
  the videos listed and the Small button that opens the tool ("2 file
  names could be tidier" Rename Files…; "1 video has stream names to fix"
  Clean Up…; "4 videos could be smaller" Re-encode…). The counts use the
  tools' own rules (`naming::suggest`, `titles::review`,
  `reencode::plan` with the default rules) on what has been probed, and
  are kept until the listing or the probes change. Nothing is said when
  nothing would change, on a device, or with Suggestions off. A hint is
  always a fact about these files, never a tip.
- **Motion.** 0.2s ease-out for pane collapse and disclosure; tooltips after
  600ms. Nothing else animates. Reduce Motion turns these off.
- **Devices.** An Android device connected by USB appears in the sidebar
  under Devices and is browsed like a folder. Copy, Paste and Move Item Here
  work as in the file manager, in every direction. Nothing is overwritten: a
  taken name arrives as "name 2". A device has no Trash, so deleting there
  asks first. Media on a device is not probed; copy it to the computer to
  inspect it.
- **Jobs.** Long work that changes files is a job: copies and moves, and
  rewrites in place (Clean Up's fixes, Remove Streams, the inspector's name
  fixes). Every job is owned by `Jobs`, not by the view that started it,
  reports through one `seer_core::job::Progress` (items, each with a stage,
  bytes and a reason when it fails) and is shown the same way. Non-modal.
  One status-bar trigger ("Copying 4 items · 44%", "Cleaning up 3 files · 12%",
  "2 jobs · 30%", with a slim bar and a chevron that says it opens) opens
  the activity popover: one block per job, one row per item with its state
  at the trailing edge, counts labelled ("4 items, 6 files"; a rewrite
  counts files), inline errors, and a labelled Small stop button: "Stop
  Copy", "Stop Move", or "Stop Rewrite", which leaves the file in hand as
  it was. No circled X means stop. A finished transfer reads "6.38 GB · 4
  items, 6 files". On completion the status bar keeps a check and "Copied
  4 items to Archive" ("Fixed 6 names and removed 9 streams in 3 files") for 4 seconds; a failed
  or stopped result keeps a visible cue in the status bar until dismissed,
  even beside a newer job. View → Show Activity (Cmd-Shift-J, Ctrl-J
  elsewhere) opens the details from the keyboard whenever a job runs or a
  receipt is retained, including the last finished one after its notice
  expires. **The receipt stays findable**: once the notice has gone, while
  the last receipt is kept, the status bar's trigger stays as a quiet
  "Recent Activity" in `secondary_label` with its chevron (S4-5), and opens
  the same details. Every ended job can be dismissed there, a success too;
  dismissing the last receipt takes the entry away and returns focus to
  where it was. **One job per file**: a file being rewritten is locked
  everywhere else. The inspector shows its progress and its job's stop
  button wherever the job was started; Clean Up shows it as "Being
  rewritten" and leaves it out. A rewrite that fails leaves its reason
  beside the file in the inspector until the file is rewritten again.
  **Rewrites take turns**: each reads and writes whole files, so a rewrite
  started while another runs waits ("Waiting for the rewrite before it"),
  listed and stoppable meanwhile, and begins when that one ends. Copies and
  moves don't wait. **Quitting never cuts a job off**: Quit, or closing the
  window, while a job runs asks first ("Quit while 2 jobs are running?",
  Stop and Quit / Cancel); Stop and Quit stops every job, leaving a file
  being rewritten as it was, and quits once they have ended. A re-encode
  is not asked about and not stopped: it goes on in its worker. A quit that
  can't be refused (logging out) removes the partial copy of any file
  being rewritten. Seer writes each job's start and end, quits and panics
  to its log (`platform::log_file`; ~/Library/Logs/Seer/Seer.log on the
  Mac).
- **Location.** With the search field active at tight widths, the current
  folder's crumb keeps enough room to be read and the parent folders stay
  reachable (the "…" menu remains). When a menu, popover or
  sheet closes, focus returns to where it was.
- **Volumes.** A mounted volume has its own drive glyph, not the startup
  disk's and not a USB plug, and an eject button that shows on hover and on
  focus. Ejecting goes through `native::eject`, off the main thread.

## Platforms

`platform.rs` holds everything that differs per OS. Views never branch on the
OS and never hard-code "⌘", "Ctrl" or a file manager's name. Only macOS is
implemented; the Windows and GNOME values are data. Debug builds take
`SEER_PLATFORM=windows|gnome` to present that OS's titlebar insets, control
side, wording, shortcut hints, Main Menu (with F10 bound) and font choice
on the Mac, with stand-in window controls (`ui::window_controls`); other
key bindings stay the host's.

`platform::chrome()` also says where the commands live (`menu`), how much
bare titlebar to keep for dragging (`drag_min`, 48pt everywhere) and whether
a hairline with 8pt either side separates Seer's last control from the
window controls (`controls_separator`). `platform::trash()` and
`platform::key_store()` name the Trash and the secret store.

**Scroll bars follow the host.** `platform::scroll_bars` turns the host's
setting, read through GPUI (`should_auto_hide_scrollbars`: AppKit's
preferred scroller style on the Mac), into the kit's mode: kept on screen
when the person asked for that, on every OS; otherwise shown while
scrolling (Windows also on hover). `theme::apply` sets it, and the window
reads it again whenever it becomes active, so a change in System Settings
is picked up.

**Every surface uses the resolved font.** Measured text, sheets, tooltips,
the activity details and the label that follows a drag all take
`theme::font` (the first installed family of `platform::Chrome::fonts`);
nothing names the compile-time `theme::FONT` at a call site.

**What is still simulation.** On this Mac, a `SEER_PLATFORM` capture shows
another OS's layout, wording and menus, but not:

- its type scale: `theme::text`, `size::ROW`, `size::SIDEBAR_ROW` and
  `size::CONTROL_SMALL` are constants of the build target, so 16 / 14 /
  12 / 11 in 28pt rows appear only in a real Windows or Linux build;
- its font: Segoe UI Variable and Adwaita Sans are not installed on the
  Mac, so the simulation falls back to the system font, as a real build
  would when a family is missing;
- its caption-button reserve, which is a constant here and should be read
  from the window (`LeftInset` / `RightInset`, the user's button layout);
- KDE's server-side decorations, file dialogs and accent source, and the
  bare-Alt, F10, Shift+F10 and Menu-key behaviour of a real window manager.

No Windows or Linux build has been made or captured; those platform rows
are designed, not verified.

**Still open** (out of reach on this Mac, or deferred by decision):

- real Windows 11, GNOME and KDE builds and their captures, with caption
  insets, the user's button layout and text scale read from the host;
- Settings in a window of its own (today a sheet), with the AI service
  and key, the subtitle language Clean Up keeps, and Re-encode's defaults;
- a selection sent to a tool lens (today a lens reads the whole folder),
  the inspector's one-file tools in bulk, and a grouped list (see the
  layout review);
- a lens that stays while browsing, once a scan can be bounded;
- a keyboard disclosure under the folder bar listing each file and its
  bytes (today a pointer tooltip names a segment), a keyboard route to an
  inspector title that still clips after two lines, and a disclosure for a
  failed Clean Up rewrite's reason (today a tooltip);
- a row cursor in Clean Up's table (today Tab reaches every disclosure
  and mark, and the paging keys scroll), and choosing the language its
  subtitle rule keeps (today English);
- the first frame of a video in place of its system icon in the
  inspector header.

| Concern | macOS | Windows 11 | GNOME |
|---|---|---|---|
| Window controls | System traffic lights, leading; 78pt kept clear | System caption buttons, trailing; 3 × 46px | Close button, trailing; 46px kept clear |
| Titlebar | 40pt | 48px (holds interactive content) | 46px header bar |
| Sidebar | Translucent over the window blur | Opaque | Opaque |
| Commands | Global menu bar | "Main Menu" button at the leading end of the titlebar | "Main Menu" button at the trailing end, before the close button |
| Drag strip | 48pt kept | 48px kept | 48px kept |
| Before window controls | — (traffic lights lead) | Hairline, 8pt either side | Hairline, 8pt either side |
| Primary modifier | ⌘ | Ctrl | Ctrl |
| Rename / open / trash | Return / Cmd-Down / Cmd-Delete | F2 / Enter / Delete | F2 / Enter / Delete |
| Back / forward / up | Cmd-[ / Cmd-] / Cmd-Up | Alt-Left / Alt-Right / Alt-Up | Alt-Left / Alt-Right / Alt-Up |
| Hidden files / sidebar / inspector | Cmd-Shift-. / Cmd-Opt-S / Cmd-Opt-I | Ctrl-H / F9 / Alt-Enter | Ctrl-H / F9 / Alt-Enter |
| Show Activity | Cmd-Shift-J | Ctrl-J | Ctrl-J |
| Open the Main Menu | — (menu bar) | F10, or Alt alone | F10, or Alt alone |
| Open the focused row's context menu | Ctrl-Return | Shift+F10, or the Menu key | Shift+F10, or the Menu key |
| Scroll bars | System setting (AppKit scroller style) | System setting | System setting |
| About Seer | App menu, first | End of the Main Menu | End of the Main Menu |
| UI font | System (SF) | Segoe UI Variable, then Segoe UI | Adwaita Sans, then Cantarell |
| Title / Body / Small / Caption | 15 / 13 / 11 / 10 | 16 / 14 / 12 / 11 | 16 / 14 / 12 / 11 |
| List row / sidebar row / Small button | 24 / 28 / 22pt | 28 / 32 / 24pt | 28 / 32 / 24pt |
| Reveal | Reveal in Finder | Show in File Explorer | Show in Files |
| Delete | Move to Trash | Delete | Move to Trash |
| Where deleted files go | Trash | Recycle Bin | Trash |
| Secret store (API keys) | Keychain | Credential Manager | keyring |
| Root volume | Macintosh HD | This PC | Computer |
| File dialogs, accent | AppKit | System | Portal and toolkit |
| Context menus | Seer's overlay | Seer's overlay | Seer's overlay |

## Tells we refuse

Row hover highlights. Pointer cursors on buttons. 14px+ body text. 40px rows.
Selection that stays saturated in an inactive window. Custom scroll bars.
Toasts. A settings page inside the main window. Badges in six colours.
Stripes below the last row. A column dropped while Name has room to give.
Another vendor's icons leading the rows of the main list. A sort the
keyboard cannot reach. A focus ring around a paragraph. A tooltip over its
own control. A control a screen reader cannot name. A context menu only
the pointer can open. A menu that hands focus to its button instead of
back to where it was.
A tooltip over its own open menu. Return that applies a change from
anywhere but the button that makes it. The
accent used for data. Fade-ins on everything. Instant tooltips. Icon-only
controls without a tooltip. A circled X that stops work. Text below 4.5:1
that carries information. A menu bar with only "Quit" in it. Translucent
text inks. Disabled text faded with opacity. A dash for "does not apply".
A keyboard that can Tab out of a sheet. A context menu bigger than the list
it opens on.

## Engineering rules

- **Stack.** Rust, GPUI via `gpui-kit` (pinned exactly). FFmpeg libraries
  in-process for probing, packet reads, lossless remuxing and
  re-encoding (`seer_core::transcode`): VideoToolbox for HEVC, SVT-AV1
  for AV1. The `ffmpeg` binary is run only by the integration tests. SQLite (`rusqlite`, bundled) for cache and job
  history. `objc2` for AppKit, ImageIO, Core Graphics (PDF pages) and
  AVFoundation (playback). syntect, with bat's grammars, for syntax
  colours.
- **Layers.** `seer-core` knows nothing about UI: file listing, probing,
  bitrate analysis, rename rules, jobs, cache. It is plain synchronous Rust
  with unit tests. `seer` is the GPUI app and calls core only from background
  tasks.
- **One source of truth per value.** Sizes, spacing, radii, colours and
  timings live in `theme.rs`; controls in `ui.rs`; OS differences in
  `platform.rs`. Formatting of sizes, durations and bitrates lives in
  `seer-core::format`. No literals at call sites.
- **Performance budget.** A folder of 10,000 entries is listed and sorted in
  under 50ms (35ms measured; `cargo test -p seer-core --release -- --ignored
  listing_speed`). Lists are virtualised, so frame cost does not grow with
  folder size. Probe results are cached by file fingerprint (size, mtime,
  head and tail hash), so nothing is probed twice. Copies and moves are at
  least as quick as `cp -c`, `ditto` and `mv` (`cargo test -p seer-core
  --release -- --ignored --nocapture copy_speed`): 5,000 small files copy
  in about 40ms on one APFS disk, where `cp -c` takes 560ms, and in
  about half `ditto`'s time to another disk.
