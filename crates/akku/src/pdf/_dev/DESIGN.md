# pdf — design record

Status: G1 proposal (2026-12-12), written from the consumer side (agentkit). Nothing is implemented. Target release:
**0.0.4**. G2 (research + public API) and later gates follow on `lib/pdf` per `.agents/workflows/NewLib.md`.

## Purpose

`akku::pdf` reads and writes PDF files natively, with zero dependencies and zero `unsafe`. It is needed because:

- **agentkit** (`LukasLow/agentkit`, `.spec/pdf.md`) gives every agent PDF tools: read, fill, annotate, export. Its
  rule is akku-first with no extra crates, so the engine has to live in akku. The agent-facing layer (`cap.pdf` +
  plugin `pdf`) only does file access, a sidecar file, and calls to external renderers; all PDF logic is here.
- **bit** (the agent built on `agentkit::core`) and other embedders run in `wasm32` too. A pure engine without I/O
  works there unchanged.
- The previous attempt in `lux` (`external/go-pdf`, Go, on pdfcpu + gofpdf) showed the requirements:
  - models fail when they must place text by a bare baseline point with a bottom-left origin; they need **text boxes
    and empty areas with their bounding boxes**;
  - writing must not rewrite or re-import pages (gofpdi copies pages and drops form fields, links and tags); it must
    **append** to the original (incremental update), so the original bytes stay untouched;
  - edits must be separable: each agent edit set becomes a real PDF layer (Optional Content Group) that viewers can
    toggle.

The primary user is blind and works with a screen reader. Text with reliable positions and reading order is therefore
the core feature, not an add-on.

## What agentkit needs (consumer requirements)

Reading:
1. Open a document from `&[u8]`: classic xref tables, xref streams, object streams, hybrid files, incremental updates
   (newest revision wins), and a **repair mode** that rebuilds the xref by scanning for `n g obj` when it is broken.
2. Page tree with inherited attributes: `MediaBox`, `CropBox`, `Rotate`, `UserUnit`, resources.
3. Stream filters: `FlateDecode` (zlib wrapper parsed in `pdf`, raw DEFLATE via
   `akku::archive::deflate::inflate`, Adler-32 via `akku::archive::checksum`) with PNG/TIFF predictors,
   `ASCIIHexDecode`, `ASCII85Decode`, `LZWDecode`, `RunLengthDecode`; `DCTDecode`/`JPXDecode` passed through as raw bytes.
4. **Text with geometry:** a content-stream interpreter (graphics state, `cm`, text matrix, `Tj`/`TJ`/`'`/`"`,
   `Tc`/`Tw`/`Tz`/`TL`/`Ts`, `q`/`Q`) that yields glyph runs with Unicode text, font name, font size in user space,
   bold/italic hints, and a bounding box in page space. Unicode comes from `ToUnicode` CMaps, standard encodings
   (WinAnsi, MacRoman, Standard, PDFDoc), `Differences`, and the Adobe glyph list; widths from `Widths`/`W` arrays or
   standard-14 metrics. Form XObjects are followed (with a depth limit).
5. **Layout grouping:** runs → lines → blocks in reading order (multi-column aware), each with a bounding box. The
   exact algorithm is a G2 decision; it must be deterministic.
6. **Vector geometry for empty areas:** rectangles (`re`), straight line segments, and their stroke/fill state, so
   agentkit can find form lines, boxes, checkboxes and table cells. akku returns the geometry; the "slot" heuristic
   stays in agentkit.
7. Image placements per page (bounding box, pixel size, filter) to detect scanned pages; raw image bytes on request.
8. AcroForm fields: fully qualified name, type (text, checkbox, radio, choice, signature), value, options, flags,
   widget rectangles with their pages.
9. Document info dictionary, raw XMP metadata, embedded files (for example ZUGFeRD/XRechnung XML), outline, links.
10. Encryption: detect and report (`Error::Encrypted` with filter, `V`, `R`). Decrypting, even with an empty user
    password (RC4/AES-128/AES-256, MD5/SHA-256 key derivation), is deferred: `akku::crypto` does not exist yet, and
    AGENTS.md rule 10 forbids from-scratch crypto. It becomes a follow-up once `akku::crypto` ships (`_dev/TODO.md`).

Writing (always as an incremental update unless a new document is built):
1. **Incremental update writer:** new and changed objects are appended with a new xref section and trailer (`Prev`).
   The output starts with the unchanged input bytes. Output is deterministic (no clock, stable object order).
2. **Optional Content Groups:** create a named OCG, register it in `OCProperties`, and wrap appended page content in
   `/OC /<name> BDC … EMC`, so each edit set is a toggleable layer.
3. **Text drawing** with the standard-14 fonts (Helvetica, Times, Courier families) in WinAnsiEncoding, which covers
   German umlauts and `ß`; a measuring API (`text width at size`) so callers can centre, wrap, and auto-size text in a
   box. Embedded TrueType subsets are deferred.
4. Simple vector drawing: lines, rectangles, check marks, filled boxes (cover), colours.
5. Annotations: text note, highlight/underline/strike-out (with `QuadPoints`), square, stamp with image appearance.
6. AcroForm: set field values and generate appearance streams (or set `NeedAppearances`, G2 decides).
7. Page edits as an update: delete, rotate, reorder, insert blank page or image page.
8. Embedded files: attach bytes with a name and MIME type (agentkit stores its layer JSON inside each export).
9. New documents: pages from JPEG (passthrough) and PNG (re-encoded with Flate), and simple text pages.
10. **Redaction:** remove text-showing operators whose glyphs intersect a rectangle by rewriting that page's content
    stream (the one deliberate exception to "append only"), plus a filled box on top. Covering alone is not redaction.

Limits (DoS): maximum input size, object count, decoded stream size (per stream and in total), nesting depth of
arrays/dictionaries, content-stream operator count, Form XObject recursion depth, page-tree depth and cycles, xref
`Prev` chain length and loops. All limits have defaults and are configurable; exceeding one is an error, never a panic
or a hang.

## Non-goals

- **No rendering/rasterizing.** Pages to images stay an external tool (MuPDF `mutool`, Ghostscript, poppler) called
  by the consumer. A pure-Rust rasterizer would be its own module.
- **No OCR.** Consumers call Tesseract and feed the boxes back.
- **No layout or typesetting engine.** Rich documents are created with Typst/papyros outside akku; akku only places
  text runs it is told to place.
- **No JavaScript, no XFA forms, no multimedia.**
- **No digital signatures** (creating or validating) in v1; signature fields are listed, not verified.
- **No writing of encrypted files** in v1.
- **No embedded-font subsetting** in v1 (standard-14 only; deferred to `_dev/TODO.md`).
- **No full PDF/A or PDF/UA conformance checking.**

## Namespace

`akku::pdf` is already reserved in `Namespace.md` (§ level-1 domain modules: "PDF generation/reading") and listed in
`docs/ROADMAP.md` as `pdf` (`native`). It stays a **flat level-1 module**; no family is needed. The row is made more
precise in this PR.

Working names for G2 (to be checked against `Namespace.md` §3–§5 there): `Document`, `Page`, `Object`, `ObjectId`,
`Dict`, `Stream`, `Rect`, `Matrix`, `TextRun`, `TextLine`, `TextBlock`, `Path`, `ImagePlacement`, `Field`, `Update`
(incremental writer), `Layer` (OCG), `Annotation`, `Font` (standard-14 with metrics), `Limits`, `Error`. No name
collides with `std`. `pdf` is not a Rust keyword and does not shadow `::core`.

Coordinates in the API are PDF user space (points, origin bottom-left) with helpers to convert to a top-left origin;
agentkit converts to millimetres itself.

## Equivalents

Prior art to study in G2 (sources and line references follow in §References at G2):

- Rust: `lopdf` (object model, incremental save), `pdf` (pdf-rs; typed object model), `pdf-extract` (text
  extraction), `printpdf` (writing), `hayro` (pure-Rust parser and renderer).
- Go: `pdfcpu` (validation, forms, page ops; used by lux), `ledongthuc/pdf` / `rsc.io/pdf` (minimal reader).
- Python: `pypdf` (pure reader/writer, incremental updates), `pdfminer.six` (layout analysis: `LAParams`, text
  grouping), `pdfplumber` (words, lines, rects for table/form detection — closest to agentkit's needs),
  `PyMuPDF` (MuPDF binding; text dict with block/line/span bboxes).
- C/C++: MuPDF (`stext` device), qpdf (structure, repair, linearization), poppler (`pdftotext -bbox-layout`).
- Spec: ISO 32000-1:2008 (PDF 1.7) and ISO 32000-2:2020 (PDF 2.0), Adobe AFM files for the standard-14 metrics,
  Adobe Glyph List.

## Dependencies

- **native**, zero external crates, zero `unsafe`, no OS access: pure functions over bytes. Tier 1 platforms and
  `wasm32` work without special cases.
- Internal: `akku::archive` (raw DEFLATE `deflate`/`inflate` with an output cap, Adler-32), `akku::bytes` if useful.
  No `akku::crypto` dependency in v1 (the module does not exist yet; see Reading 10).
- Data: standard-14 font metrics and the Adobe Glyph List as generated Rust tables. GUESS: the Adobe Core14 AFM
  license permits redistribution with its notice; G2 must confirm it and add the notice to `THIRD_PARTY_LICENSES`.

## Suggested delivery

Two PRs on `lib/pdf`, targeting 0.0.4 if the gates allow:

- **PR-A (read):** object model, parser + repair, filters, page tree, text runs/lines/blocks with geometry, vector
  geometry, image placements, AcroForm read, metadata/attachments read, limits.
- **PR-B (write):** incremental update writer, OCG layers, standard-14 text with measuring, drawing, annotations,
  AcroForm fill, page edits, attachments, new documents from images, redaction.

Test corpus: documents generated by PR-B's writer, hand-written minimal PDFs for each xref/filter variant, broken
files for repair and DoS cases, and real-world samples (for example `lux/external/go-pdf/testdata/fillable-form.pdf`
and `scan.pdf`, after checking their license).
