# pdf — backlog

Deferred candidates from the G1 proposal (DESIGN.md §Non-goals). G2 adds what it defers.

- Embedded TrueType/OpenType fonts with subsetting, for scripts outside WinAnsi. (origin: DESIGN.md §Non-goals)
- Decrypting files (empty or given user password; RC4/AES-128/AES-256), and writing encrypted files; blocked on
  `akku::crypto`. (origin: DESIGN.md §Reading 10)
- Digital signatures: list, validate, create. (origin: DESIGN.md §Non-goals)
- Tagged PDF structure tree read access (reading order from tags when present). (origin: agentkit `.spec/pdf.md`)
- Table detection on top of text lines + vector geometry. (origin: pdfplumber prior art)
- Linearization and full rewrite/compaction (`qpdf`-style save). (origin: DESIGN.md §Writing 1)
- Pure-Rust rasterizer as a separate module. (origin: DESIGN.md §Non-goals)
