# libghostty-vt local patches

This file tracks intentional local changes applied on top of the vendored
`libghostty-vt` source. Remove a patch only when the vendored source commit
contains the upstream behavior and the listed verification still passes.

## 0002 expose modifyOtherKeys mode through terminal data

status: active

patch: `vendor/patches/libghostty-vt/0002-expose-modify-other-keys-mode.patch`

herdr issue: none; fixes the performance regression exposed by
https://github.com/herdrdev/herdr/pull/2303

upstream discussion: not opened

upstream pr: not opened

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/include/ghostty/vt/terminal.h`
- `vendor/libghostty-vt/src/terminal/c/terminal.zig`

reason: Herdr must know whether xterm modifyOtherKeys mode 2 is active to
request printable key releases from the outer terminal. The formatter API can
recover this fact only by formatting the active screen and scrollback. A typed
terminal-data query exposes the authoritative scalar without formatting or
allocation. The local query uses value 41; upstream now owns the previous
local value 33 for VT processing errors.

remove when: the vendored source exposes an equivalent scalar query for
modifyOtherKeys mode 2 and Herdr can use it without this patch.

verification:

```sh
just test-one modify_other_keys
just test-one host_report_all_supplies_printable_releases_for_event_type_only_panes
just maintenance-test
just ui-hot-path-architecture-test
```

The former grapheme-default patch is replaced by upstream's public
`GHOSTTY_TERMINAL_OPT_MODE_DEFAULT` API. Herdr configures mode 2027 through that
API and tests that RIS restores it after a child disables it. The Wuffs C-only
mirror fix from Ghostty PR 13789 is also included in this vendored base.

## 0004 fix hosted Wuffs builds

status: active

patch: `vendor/patches/libghostty-vt/0004-fix-hosted-wuffs-builds.patch`

herdr issue: none; preserves Windows cross-compilation and non-SIMD hosted builds

upstream discussion: not opened

upstream pr: not opened

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/pkg/wuffs/build.zig`
- `vendor/libghostty-vt/pkg/wuffs/src/main.zig`

reason: Wuffs now needs MSVC libc headers when targeting Windows. Zig's
`--libc` configuration reaches C compilation, but the translate-c dependency
requires its own explicit configuration. Forward the same file so cross-builds
can use an actual Windows SDK instead of changing the target ABI or skipping
compilation. Native builds without a libc override are unchanged.

The no-libc Wuffs module also exports hidden weak calloc/free stubs. On hosted
Linux with SIMD disabled, those definitions override the Rust executable's
libc allocator, causing immediate allocation failures. Limit the stubs to
freestanding targets; hosted embedders resolve these symbols through libc.

remove when: upstream forwards the build's libc configuration to the Wuffs
translator and prevents hosted allocator interposition, and both Windows
cross-compilation and non-SIMD native tests pass without this patch.

verification:

```sh
LIBGHOSTTY_VT_WINDOWS_LIBC=/path/to/windows-libc.txt just windows-lint
LIBGHOSTTY_VT_SIMD=false just test-one ghostty
just maintenance-test
```

## 0005 bounded word selection for wrapped link activation

status: active

patch: `vendor/patches/libghostty-vt/0005-bounded-word-selection.patch`

herdr issue: https://github.com/herdrdev/herdr/issues/1282

upstream discussion: not opened

upstream pr: not opened; related merged PR https://github.com/ghostty-org/ghostty/pull/10132
implements URL selection in the application layer, not the libghostty C API.

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/include/ghostty/vt/selection.h`
- `vendor/libghostty-vt/src/lib_vt.zig`
- `vendor/libghostty-vt/src/terminal/Screen.zig`
- `vendor/libghostty-vt/src/terminal/c/main.zig`
- `vendor/libghostty-vt/src/terminal/c/selection.zig`

reason: Ctrl+click must resolve a wrapped token beyond the visible viewport
without scanning an arbitrarily long logical line. The new, opt-in API shares
one cell-inspection budget across both directions and returns no selection on
exhaustion, never a truncated link. Its scan skips wide-character spacer cells.
The existing word-selection functions and option layouts remain unchanged;
only Herdr's link activation uses the new function.

remove when: upstream provides an equivalent bounded, wrap-aware selection API
that handles wide-character spacers, and Herdr passes the tests below using it
without this patch.

verification:

```sh
just test-one link_target
just test-one link_activation
just test-one ctrl_click
just check
```

## 0006 clear screen while preserving the cursor line

status: active

patch: `vendor/patches/libghostty-vt/0006-clear-screen-preserving-cursor-line.patch`

herdr issue: none; requested in https://github.com/herdrdev/herdr/discussions/545

upstream discussion: not opened

upstream pr: not opened

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/include/ghostty/vt/terminal.h`
- `vendor/libghostty-vt/src/lib_vt.zig`
- `vendor/libghostty-vt/src/terminal/c/main.zig`
- `vendor/libghostty-vt/src/terminal/c/terminal.zig`

reason: Herdr needs an explicit screen/history clear that preserves the cursor's
visible soft-wrapped line without writing to the child or interrupting a partial
VT sequence. The new C function operates directly on the screen, leaves alternate
screens untouched, clears image placements, and marks the result dirty.

remove when: the vendored C API provides an equivalent parser-independent clear
operation preserving the visible cursor line, and Herdr passes the checks below
using it without this patch.

verification:

```sh
just test-one clear_pane
just maintenance-test
just check
```

## 0007 experimental encoded PNG and immutable source retention

status: active

patch: `vendor/patches/libghostty-vt/0007-experimental-png-retention.patch`

herdr issue: none; maintainer-directed native Kitty forwarding experiment

upstream discussion: not opened

upstream pr: not opened

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/include/ghostty/vt/terminal.h`
- `vendor/libghostty-vt/include/ghostty/vt/kitty_graphics.h`
- `vendor/libghostty-vt/src/terminal/c/terminal.zig`
- `vendor/libghostty-vt/src/terminal/c/kitty_graphics.zig`
- `vendor/libghostty-vt/src/terminal/kitty/graphics_image.zig`
- `vendor/libghostty-vt/src/terminal/kitty/graphics_exec.zig`
- `vendor/libghostty-vt/src/terminal/kitty/graphics_storage.zig`

reason: An explicitly enabled embedding mode retains structurally validated,
quiet PNG uploads as encoded bytes, avoiding pixel decoding before forwarding
through a multiplexer. The existing raw getters retain their meaning; separate
getters expose retained PNG bytes. Queries and response-bearing uploads retain
full validation, and animation operations materialize pixels transactionally.
Storage reserves both encoded bytes and expected decoded size.

This is default-off and experimental: CRC-valid corrupt compressed pixels may
be rejected later than in normal mode, including after placement. Quiet mode
suppresses replies, not validation semantics; this patch is not a claim of full
protocol-equivalent transparent forwarding. Herdr exercises this mode only in
tests; production PNG uploads retain full decoding and validation.

A separate default-off snapshot callback retains host-owned immutable raw RGBA
file backing before reading pixels. Herdr installs this callback automatically
on Linux, using same-filesystem CoW snapshots. It never retains a mutable producer pathname. Unsupported snapshots
use the original loader; animation materializes pixels transactionally. Backing
ownership and bounded reads are explicit in the embedding ABI.

remove when: upstream provides an equivalent opt-in owned encoded-image
representation and immutable host-backed raw sources with bounded storage,
strict query handling and lazy pixel materialization, or this experiment is retired.

verification:

```sh
just test-one native_source
just test-one png_forward_tests
just test-one kitty_png_replacement
just test-one kitty_file_image_survives
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter='experimental PNG')
just check
```

## 0008 keep cursor hyperlink across page replacement

status: active

patch: `vendor/patches/libghostty-vt/0008-cursor-hyperlink-page-replace.patch`

herdr issue: https://github.com/herdrdev/herdr/issues/5296

upstream discussion: not opened

upstream pr: not opened

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/src/terminal/Screen.zig`

reason: Moving the cursor onto another page while a hyperlink and a
non-default style are active can grow that page. Growth replaces the page,
re-adds the same heap hyperlink, and frees it. The outer move then clears
the pointer without clearing the id that replacement just installed, so
`endHyperlink` dereferences null and the server dies. The same sequence is
still present on upstream main (`cursorChangePin` around line 1606 and
`cursorPageReplaced` around line 706 at 22fa134a0). This is not the one-row
scrollback prune fixed by 65ff54c67.

The same function also crashes when style migration hits the maximum style
capacity: the page split moves the cursor again, and the nested pin change
releases hyperlink id 0 from a page that no longer holds it. The patch skips
that release when an outer pin change already released the link.

remove when: the vendored source keeps the cursor hyperlink alive across a
page replacement or page split during a pin change, and both Screen tests
below pass without this patch.

verification:

```sh
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter='cursorAbsolute across a full page keeps the hyperlink')
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter='cursorAbsolute keeps the hyperlink when style migration splits the page')
just maintenance-test
```

## 0009 drop images in erased history

status: active

patch: `vendor/patches/libghostty-vt/0009-drop-images-in-erased-history.patch`

herdr issue: none; found when a Kitty picture left by an ended program came
back in the top-left corner of the pane as soon as the next program cleared
the scrollback at its start

upstream discussion: https://github.com/ghostty-org/ghostty/issues/14831

upstream pr: fixed upstream by `9cac2bd0cf5a4de233e05851d1aaa1347f5baf7f`

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/src/terminal/Screen.zig`
- `vendor/libghostty-vt/src/terminal/kitty/graphics_storage.zig`

reason: Erasing scrollback (`CSI 3 J`) moves the tracked pins of erased rows
to the top-left of the remaining rows. Image placements in the scrollback
followed their pins and became visible again there. The patch backports the
upstream fix, which removes such placements and their relative children before
the rows are erased. It also covers a screen without scrollback that loses its
first rows when it gets shorter, which upstream still handles without removing
the placements.

remove when: the vendored source contains the upstream commit and drops
placements when a screen without scrollback shrinks, so that the tests below
pass without this patch.

verification:

```sh
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter='erase scrollback removes placements in history')
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter='partial history erase keeps later history placements')
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter='shrinking without scrollback removes placements')
just test-one kitty_image_in_erased_history
just maintenance-test
```

## 0010 carry managed capacity across output pages

status: active

patch: `vendor/patches/libghostty-vt/0010-carry-managed-page-capacity.patch`

herdr issue: none; found while profiling sustained OSC 8 output

upstream discussion: none

upstream pr: none; the clone cache follows upstream
`4ef44bc84`

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/src/terminal/PageList.zig`
- `vendor/libghostty-vt/src/terminal/Terminal.zig`
- `vendor/libghostty-vt/src/terminal/hash_map.zig`
- `vendor/libghostty-vt/src/terminal/hyperlink.zig`
- `vendor/libghostty-vt/src/terminal/page.zig`

reason: Sustained linked output exhausted the default managed capacity of every
new page, and each time the page was rebuilt with its rows cloned. A new page
now starts with a bounded capacity based on what the preceding page used, and
cloning rows reuses the last mapped link.

remove when: the vendored source avoids repeated page growth for sustained
linked output and both tests below pass without this patch.

verification:

```sh
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter='consecutive linked pages carry capacity')
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter='link clone cache matches uncached')
just maintenance-test
```

## 0011 reuse compressed pages during column resize

status: active

patch: `vendor/patches/libghostty-vt/0011-reuse-compressed-pages-during-resize.patch`

herdr issue: none; found while profiling window and split drags with long scrollback

upstream discussion: none

upstream pr: none; page reuse is adapted from upstream
`06546f264`, `a36396e02`, `0aa22921c` and `cc975a401`

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/include/ghostty/vt/terminal.h`
- `vendor/libghostty-vt/src/lib_vt.zig`
- `vendor/libghostty-vt/src/terminal/PageList.zig`
- `vendor/libghostty-vt/src/terminal/Terminal.zig`
- `vendor/libghostty-vt/src/terminal/c/main.zig`
- `vendor/libghostty-vt/src/terminal/c/terminal.zig`
- `vendor/libghostty-vt/src/terminal/compress/Page.zig`
- `vendor/libghostty-vt/src/terminal/page.zig`

reason: Every width change decompressed and rewrote the whole scrollback.
Pages whose rows do not change now move as they are, compressed or not.
`ghostty_terminal_resize_preserves_bottom_text` tells Herdr when a resize
cannot blank the bottom of the screen, so it need not format recent history
before each step.

remove when: the vendored source moves unchanged pages during reflow, offers
an equivalent of the query above, and the tests below pass without this patch.

verification:

```sh
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter=PageList -Dtest-filter='Terminal: resize' -Dtest-filter=compress)
just test-one dirty_patch_after_resize_carries_exact_metrics
just test-one hidden_resize_schedules_another_compression_pass
just maintenance-test
```

## 0012 batch render-state row style queries

status: active

patch: `vendor/patches/libghostty-vt/0012-batch-render-row-styles.patch`

herdr issue: none; found while profiling tab switches

upstream discussion: none

upstream pr: none

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/include/ghostty/vt/render.h`
- `vendor/libghostty-vt/src/lib_vt.zig`
- `vendor/libghostty-vt/src/terminal/c/main.zig`
- `vendor/libghostty-vt/src/terminal/c/render.zig`

reason: Read the styles of selected columns in one call, without moving the
cell iterator or changing the existing ABI.

remove when: upstream offers an equivalent bulk style query and the tests
below pass without this patch.

verification:

```sh
just test-one bulk_row_render_matches_per_cell_for_randomized_styles_and_symbols
just test-one blank_row_render_uses_only_row_ffi_calls
just maintenance-test
```

## 0013 bound kitty image work

status: active

patch: `vendor/patches/libghostty-vt/0013-bound-kitty-image-work.patch`

herdr issue: none; found while profiling panes with thousands of images

upstream discussion: none

upstream pr: none

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/include/ghostty/vt/kitty_graphics.h`
- `vendor/libghostty-vt/src/lib_vt.zig`
- `vendor/libghostty-vt/src/terminal/c/kitty_graphics.zig`
- `vendor/libghostty-vt/src/terminal/c/main.zig`
- `vendor/libghostty-vt/src/terminal/kitty/graphics_storage.zig`

reason: Reaching the storage limit rescanned every image and placement for
each evicted image, and drawing a frame located every placement from the start
of history. Eviction now orders its candidates once, and a frame reads only the
pages around the viewport.

remove when: upstream evicts and lists visible placements without those scans and
the tests below pass without this patch.

verification:

```sh
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter=kitty -Dtest-filter=graphics)
just maintenance-test
```

## 0014 read compressed history in place

status: active

patch: `vendor/patches/libghostty-vt/0014-read-compressed-history-in-place.patch`

herdr issue: none; found while profiling copying and editing long scrollback

upstream discussion: none

upstream pr: none

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/src/terminal/PageList.zig`
- `vendor/libghostty-vt/src/terminal/c/formatter.zig`
- `vendor/libghostty-vt/src/terminal/c/selection.zig`
- `vendor/libghostty-vt/src/terminal/compress/Page.zig`
- `vendor/libghostty-vt/src/terminal/formatter.zig`

reason: Formatting restored every compressed page and left it resident, and it
visited each blank cell. Sparse pages now keep an index of their row prefixes,
other pages are decoded into one reused buffer, and blank tails are skipped.

remove when: upstream formats compressed pages without restoring them and the
tests below pass without this patch.

verification:

```sh
(cd vendor/libghostty-vt && zig build test-lib-vt -Dtest-filter=formatter -Dtest-filter=compress -Dtest-filter=PageList)
just maintenance-test
```

## 0015 borrow grid rows

status: active

patch: `vendor/patches/libghostty-vt/0015-borrow-grid-rows.patch`

herdr issue: none; found while profiling copy-mode motions over long wrapped lines

upstream discussion: none

upstream pr: none

vendored base: `44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51`

local files:

- `vendor/libghostty-vt/include/ghostty/vt/grid_ref.h`
- `vendor/libghostty-vt/src/lib_vt.zig`
- `vendor/libghostty-vt/src/terminal/c/grid_ref.zig`
- `vendor/libghostty-vt/src/terminal/c/main.zig`

reason: `ghostty_grid_ref_row_view` lends the cells of one row, so a motion can
scan them without one call and one copy per cell.

remove when: upstream offers an equivalent row view and the tests below pass
without this patch.

verification:

```sh
cargo nextest run copy_motion borrowed_rows
just maintenance-test
```
