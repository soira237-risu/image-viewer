# jxl-jbr 0.2.1, patched

The JPEG rebuilding part of [jxl-oxide](https://github.com/tirr-c/jxl-oxide) (MIT OR Apache-2.0),
as published on crates.io, plus the fixes below. `[patch.crates-io]` in the workspace's `Cargo.toml`
puts it in the place of the published crate.

| Change | Without it | Upstream |
|---|---|---|
| Scan geometry from the frame's sampling factors, not the scan's | Progressive JPEGs with 4:2:0, 4:2:2 or 4:4:0 chroma panic, or come back damaged without an error | [#508](https://github.com/tirr-c/jxl-oxide/pull/508), open |
| DHT segments that are empty or define no codes | Panic | [#543](https://github.com/tirr-c/jxl-oxide/pull/543), open |
| Equal sampling factors on every component are not subsampling | Damaged JPEG without an error | the `jxl-jbr` half of [#510](https://github.com/tirr-c/jxl-oxide/pull/510), open |
| Frames with adaptive LF smoothing are accepted | JPEG XL files that libjxl 0.13 makes from 4:4:4 JPEGs are refused | not reported |

Drop this folder and the `[patch.crates-io]` entry once a published `jxl-jbr` has all four. The
doubled comment marker of 0.2.1 (fixed upstream in
[#517](https://github.com/tirr-c/jxl-oxide/pull/517)) is undone in `iv-codec`
(`undouble_comment_markers`), which can go at the same time.
