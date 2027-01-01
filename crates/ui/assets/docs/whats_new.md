# What's New in Den {{version}}

### Faster, Lighter Editor
- **Zero-copy per-line text shaping cache:** Typing or smooth scrolling now only re-shapes the line that changed instead of re-shaping every visible line with CoreText.
- **Idle & cursor-blink layout cache:** Cursor blinking, status updates, and activity in neighboring splits no longer re-run Tree-sitter highlighting or text shaping on unchanged editor viewports.
- **Instant auto-close pairs on large files:** Typing brackets or quotes reuses the highlighter's incremental Tree-sitter parse tree instead of reparsing the entire file from scratch on the UI thread.
- **No full-file copy on every keystroke:** Non-Markdown tabs no longer convert the entire buffer to a `String` on every edit.
- **Non-blocking search & Cmd-hover:** Find in large files (>128 KB) runs off the UI thread with debounce, navigation skips O(N) `Rope::eq` scans, and Cmd-hover path checks run in the background.
- **Lighter syntax highlighting:** Reuses Tree-sitter query cursors, pre-interns capture names, caches injected language queries globally, and validates background parses in O(1).

### Smoother Terminal & Lighter Agent
- **Per-run `ShapedLine` cache:** Terminal repaints reuse shaped runs across frames so single-line updates and cursor blinks skip CoreText for unchanged rows.
- **Zero-allocation cell scanning & frame coalescing:** Eliminates per-cell `Font` clones and block-character heap allocations, coalesces heavy output bursts smoothly (~120 fps) while keeping interactive typing at zero added latency.
- **Non-blocking Cmd-hover & debounced Find:** Path checks run off the UI thread, logical-line scanning is bounded on large scrollbacks, and Cmd-F debounces on large histories.
- **Lower background CPU:** Removes redundant PTY chunk copies in the agent, fixes `.gitignore` filtering on symlinked workspaces, and reduces background `ps` polling.

### Reliability & Bug Fixes
- Fixed a potential Tree-sitter panic on full-text replacement timeouts and prevented stale background folds from applying.
- Fixed `tab.dirty` getting out of sync when a save fails or encounters a disk conflict.
- Prevented `den edit` tabs from ever being sent to formatters and queued rapid consecutive saves in order.
- Scoped completion resolution caching to the active completion list so signatures never bleed across unrelated types.
- Fixed GPU texture leaks when switching image previews, `move_lines` selection clamping on the last line, and async race conditions in File Tree, History, Changes, Search, and Terminal restore.
