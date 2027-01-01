//! In-process PDF text extraction using the pure-Rust `pdfc` crates.
//!
//! Replaces spawning `pdftotext` (poppler) for every PDF. The output is
//! already formatted as `{line_prefix}Page {n}: {line}` so it does not need
//! to go through the `postprocpagebreaks` / `postprocprefix` adapters.

use super::*;
use crate::adapted_iter::one_file;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use lazy_static::lazy_static;
use log::debug;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use tokio::io::AsyncReadExt;

static EXTENSIONS: &[&str] = &["pdf"];

/// Maximum PDF input size in bytes read into memory (256 MiB).
const MAX_PDF_INPUT_BYTES: usize = 256 << 20;
/// Maximum number of PDF pages extracted from a single document.
const MAX_PDF_PAGES: usize = 100_000;
/// Maximum accumulated UTF-8 output bytes emitted per PDF (256 MiB).
const MAX_PDF_OUTPUT_BYTES: usize = 256 << 20;
/// Maximum indirect objects accepted by `pdfc_core::LoadOptions`.
const MAX_PDF_OBJECTS: usize = 500_000;
/// Output buffer bytes reserved up front per page (a capacity hint only).
const OUTPUT_RESERVE_BYTES_PER_PAGE: usize = 512;
/// Upper bound in bytes on the output buffer reserved up front.
const MAX_OUTPUT_RESERVE_BYTES: usize = 1 << 20;
/// Bytes of the fixed `"Page "` + `": "` + `"\n"` parts of one output line.
const PAGE_LINE_FIXED_BYTES: usize = "Page ".len() + ": ".len() + "\n".len();

lazy_static! {
    static ref METADATA: AdapterMeta = AdapterMeta {
        name: "pdfc".to_owned(),
        version: 1,
        description: "Extracts plain text from PDF files in-process using pdfc (pure Rust)"
            .to_owned(),
        recurses: false,
        fast_matchers: EXTENSIONS
            .iter()
            .map(|s| FastFileMatcher::FileExtension(s.to_string()))
            .collect(),
        slow_matchers: Some(vec![FileMatcher::MimeType("application/pdf".to_owned())]),
        keep_fast_matchers_if_accurate: true,
        disabled_by_default: false,
    };
}

/// Resource limits applied to one extraction.
#[derive(Clone, Copy, Debug)]
struct ExtractLimits {
    max_pages: usize,
    max_output_bytes: usize,
}

const DEFAULT_LIMITS: ExtractLimits = ExtractLimits {
    max_pages: MAX_PDF_PAGES,
    max_output_bytes: MAX_PDF_OUTPUT_BYTES,
};

#[derive(Default, Clone)]
pub struct PdfAdapter;

impl PdfAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl GetMetadata for PdfAdapter {
    fn metadata(&self) -> &AdapterMeta {
        &METADATA
    }
}

#[async_trait]
impl FileAdapter for PdfAdapter {
    async fn adapt(
        &self,
        ai: AdaptInfo,
        _detection_reason: &FileMatcher,
    ) -> Result<AdaptedFilesIterBox> {
        let AdaptInfo {
            filepath_hint,
            is_real_file,
            archive_recursion_depth,
            inp,
            line_prefix,
            postprocess,
            config,
        } = ai;
        let bytes = read_pdf_input(inp, is_real_file, &filepath_hint).await?;
        // Without postprocessing the caller asked for no filename prefixes.
        let prefix = if postprocess {
            line_prefix.clone()
        } else {
            String::new()
        };
        // A panic inside the blocking task surfaces as a JoinError, not a crash.
        let output =
            tokio::task::spawn_blocking(move || extract_pdf_text(&bytes, &prefix, DEFAULT_LIMITS))
                .await
                .context("joining pdfc extraction task")??;

        let mut output_hint = OsString::from(filepath_hint);
        output_hint.push(".txt");
        Ok(one_file(AdaptInfo {
            filepath_hint: PathBuf::from(output_hint),
            is_real_file: false,
            archive_recursion_depth: archive_recursion_depth.saturating_add(1),
            inp: Box::pin(std::io::Cursor::new(output)),
            line_prefix,
            // Already valid UTF-8 with the line prefix and page numbers applied.
            postprocess: false,
            config,
        }))
    }
}

/// `limit + 1` as a read budget, so reads can detect inputs over `limit`.
fn read_budget(limit: usize) -> u64 {
    u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1)
}

/// Reads the whole PDF into memory, rejecting inputs over `MAX_PDF_INPUT_BYTES`.
async fn read_pdf_input(inp: ReadBox, is_real_file: bool, path: &Path) -> Result<Vec<u8>> {
    if !is_real_file {
        return read_stream_bounded(inp, MAX_PDF_INPUT_BYTES).await;
    }
    // Read the file directly in one blocking call instead of many async chunks.
    drop(inp);
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || read_file_bounded(&path, MAX_PDF_INPUT_BYTES))
        .await
        .context("joining PDF read task")?
}

async fn read_stream_bounded(inp: ReadBox, limit: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    inp.take(read_budget(limit))
        .read_to_end(&mut buf)
        .await
        .context("reading PDF input")?;
    ensure!(
        buf.len() <= limit,
        "PDF input exceeds maximum supported size of {limit} bytes"
    );
    Ok(buf)
}

fn read_file_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening PDF file {}", path.display()))?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    ensure!(
        len <= u64::try_from(limit).unwrap_or(u64::MAX),
        "PDF input of {len} bytes exceeds maximum supported size of {limit} bytes"
    );
    // The file may change after the size check, so the read stays bounded too.
    let capacity = usize::try_from(len).unwrap_or(limit).min(limit);
    let mut buf = Vec::with_capacity(capacity);
    file.take(read_budget(limit))
        .read_to_end(&mut buf)
        .with_context(|| format!("reading PDF file {}", path.display()))?;
    ensure!(
        buf.len() <= limit,
        "PDF input exceeds maximum supported size of {limit} bytes"
    );
    Ok(buf)
}

/// Extracts the text of every page as `{prefix}Page {n}: {line}\n` lines.
///
/// Pages that fail to extract are skipped; the document fails only when no
/// page at all could be extracted.
fn extract_pdf_text(bytes: &[u8], prefix: &str, limits: ExtractLimits) -> Result<Vec<u8>> {
    let load_options = pdfc_core::LoadOptions {
        max_objects: MAX_PDF_OBJECTS,
        ..pdfc_core::LoadOptions::default()
    };
    let doc =
        pdfc_core::Document::load_with(bytes, &load_options).context("loading PDF document")?;
    if doc.is_encrypted() {
        bail!("PDF is encrypted and requires a password");
    }
    let page_count = doc.page_ids().len();
    ensure!(
        page_count <= limits.max_pages,
        "PDF page count {page_count} exceeds limit {}",
        limits.max_pages
    );
    let options = pdfc_text::TextOptions::new().order(pdfc_text::ReadingOrder::TopDown);
    let reserve = page_count
        .saturating_mul(OUTPUT_RESERVE_BYTES_PER_PAGE)
        .min(MAX_OUTPUT_RESERVE_BYTES)
        .min(limits.max_output_bytes);
    let mut out = Vec::with_capacity(reserve);
    let mut extracted_pages: usize = 0;
    let mut first_err: Option<pdfc_core::Error> = None;
    for page_num in 1..=page_count {
        let page = u32::try_from(page_num).context("PDF page number out of range")?;
        match pdfc_text::text_content(&doc, page, &options) {
            Ok(content) => {
                extracted_pages += 1;
                write_page(&mut out, prefix, page_num, &content.text(), limits)?;
            }
            Err(err) => {
                debug!("pdfc: skipping page {page_num}: {err}");
                first_err.get_or_insert(err);
            }
        }
    }
    if extracted_pages == 0
        && let Some(err) = first_err
    {
        return Err(anyhow::Error::new(err).context("extracting PDF text"));
    }
    assert!(extracted_pages <= page_count);
    assert!(out.len() <= limits.max_output_bytes);
    Ok(out)
}

/// Writes one page; an empty page still gets a line to keep page numbering visible.
fn write_page(
    out: &mut Vec<u8>,
    prefix: &str,
    page_num: usize,
    text: &str,
    limits: ExtractLimits,
) -> Result<()> {
    if text.is_empty() {
        return push_line(out, prefix, page_num, "", limits.max_output_bytes);
    }
    for line in text.split_terminator('\n') {
        push_line(out, prefix, page_num, line, limits.max_output_bytes)?;
    }
    Ok(())
}

/// Appends `{prefix}Page {page_num}: {line}\n`, failing before `out` would exceed `max_output_bytes`.
fn push_line(
    out: &mut Vec<u8>,
    prefix: &str,
    page_num: usize,
    line: &str,
    max_output_bytes: usize,
) -> Result<()> {
    assert!(out.len() <= max_output_bytes);
    let digits = page_num.checked_ilog10().map_or(1, |d| d as usize + 1);
    let line_bytes = prefix
        .len()
        .checked_add(PAGE_LINE_FIXED_BYTES)
        .and_then(|n| n.checked_add(digits))
        .and_then(|n| n.checked_add(line.len()));
    let remaining = max_output_bytes - out.len();
    match line_bytes {
        Some(n) if n <= remaining => {}
        _ => bail!("PDF text output exceeds maximum of {max_output_bytes} bytes"),
    }
    let start = out.len();
    write!(out, "{prefix}Page {page_num}: ").context("formatting PDF text")?;
    if line.as_bytes().contains(&b'\t') {
        for &b in line.as_bytes() {
            out.push(if b == b'\t' { b' ' } else { b });
        }
    } else {
        out.extend_from_slice(line.as_bytes());
    }
    out.push(b'\n');
    debug_assert_eq!(Some(out.len() - start), line_bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{preproc::loop_adapt, test_utils::*};
    use pretty_assertions::assert_eq;
    use tokio::fs::File;

    const SHORT_PDF_TEXT: &str =
        "PREFIX:Page 1: hello world\nPREFIX:Page 1: this is just a test.\nPREFIX:Page 1: 1\n";

    async fn adapt_to_string(ai: AdaptInfo, d: FileMatcher) -> Result<String> {
        let adapter = PdfAdapter::new();
        let r = loop_adapt(&adapter, d, ai).await?;
        Ok(String::from_utf8(adapted_to_vec(r).await?)?)
    }

    #[tokio::test]
    async fn pdf_short_fs() -> Result<()> {
        let filepath = test_data_dir().join("short.pdf");
        let (a, d) = simple_fs_adapt_info(&filepath).await?;
        assert_eq!(adapt_to_string(a, d).await?, SHORT_PDF_TEXT);
        Ok(())
    }

    #[tokio::test]
    async fn pdf_short_stream() -> Result<()> {
        let filepath = test_data_dir().join("short.pdf");
        let (a, d) = simple_adapt_info(&filepath, Box::pin(File::open(&filepath).await?));
        assert_eq!(adapt_to_string(a, d).await?, SHORT_PDF_TEXT);
        Ok(())
    }

    #[tokio::test]
    async fn pdf_output_path_hint() -> Result<()> {
        let filepath = test_data_dir().join("short.pdf");
        let (a, d) = simple_fs_adapt_info(&filepath).await?;
        let mut files = PdfAdapter::new().adapt(a, &d).await?;
        let file = tokio_stream::StreamExt::next(&mut files)
            .await
            .context("no output file")??;
        assert_eq!(file.filepath_hint, test_data_dir().join("short.pdf.txt"));
        assert_eq!(file.archive_recursion_depth, 1);
        assert!(!file.postprocess);
        assert!(!file.is_real_file);
        Ok(())
    }

    #[tokio::test]
    async fn pdf_twoblankpages() -> Result<()> {
        let filepath = test_data_dir().join("twoblankpages.pdf");
        let (a, d) = simple_fs_adapt_info(&filepath).await?;
        assert_eq!(
            adapt_to_string(a, d).await?,
            "PREFIX:Page 1: \nPREFIX:Page 2: \nPREFIX:Page 3: Hello World\n"
        );
        Ok(())
    }

    #[tokio::test]
    async fn pdf_wasteland_multipage() -> Result<()> {
        let filepath = test_data_dir().join("../wasteland.pdf");
        let (a, d) = simple_fs_adapt_info(&filepath).await?;
        let out = adapt_to_string(a, d).await?;
        assert!(out.starts_with("PREFIX:Page 1: "));
        assert!(out.contains("PREFIX:Page 27: "));
        assert!(!out.contains("PREFIX:Page 28: "));
        assert!(out.lines().all(|l| l.starts_with("PREFIX:Page ")));
        for needle in ["April is the cruellest month", "HURRY UP PLEASE", "Shantih"] {
            assert!(out.contains(needle), "missing {needle:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn pdf_no_prefix() -> Result<()> {
        let filepath = test_data_dir().join("short.pdf");
        let (mut a, d) = simple_fs_adapt_info(&filepath).await?;
        a.postprocess = false;
        assert_eq!(
            adapt_to_string(a, d).await?,
            "Page 1: hello world\nPage 1: this is just a test.\nPage 1: 1\n"
        );
        Ok(())
    }

    #[tokio::test]
    async fn pdf_invalid_input_is_error() -> Result<()> {
        let filepath = test_data_dir().join("short.pdf");
        let not_pdf: &[u8] = b"this is definitely not a PDF file\n";
        let (a, d) = simple_adapt_info(&filepath, Box::pin(not_pdf));
        assert!(adapt_to_string(a, d).await.is_err());

        let (a, d) = simple_adapt_info(&filepath, Box::pin(&b""[..]));
        assert!(adapt_to_string(a, d).await.is_err());
        Ok(())
    }

    #[test]
    fn pdf_truncated_inputs_never_panic() -> Result<()> {
        let bytes = std::fs::read(test_data_dir().join("short.pdf"))?;
        let step = (bytes.len() / 64).max(1);
        for len in (0..bytes.len()).step_by(step) {
            // Either outcome is fine; the extraction must only return.
            let _ = extract_pdf_text(&bytes[..len], "", DEFAULT_LIMITS);
        }
        assert!(extract_pdf_text(&bytes[..16], "", DEFAULT_LIMITS).is_err());
        Ok(())
    }

    #[test]
    fn pdf_output_limit_exact_and_plus_one() -> Result<()> {
        let bytes = std::fs::read(test_data_dir().join("short.pdf"))?;
        let exact = SHORT_PDF_TEXT.len();
        let limits = |max_output_bytes| ExtractLimits {
            max_pages: MAX_PDF_PAGES,
            max_output_bytes,
        };
        let out = extract_pdf_text(&bytes, "PREFIX:", limits(exact))?;
        assert_eq!(String::from_utf8(out)?, SHORT_PDF_TEXT);
        assert!(extract_pdf_text(&bytes, "PREFIX:", limits(exact - 1)).is_err());
        assert!(extract_pdf_text(&bytes, "PREFIX:", limits(0)).is_err());
        Ok(())
    }

    #[test]
    fn pdf_page_limit_exact_and_plus_one() -> Result<()> {
        let bytes = std::fs::read(test_data_dir().join("twoblankpages.pdf"))?;
        let limits = |max_pages| ExtractLimits {
            max_pages,
            max_output_bytes: MAX_PDF_OUTPUT_BYTES,
        };
        assert!(extract_pdf_text(&bytes, "", limits(3)).is_ok());
        assert!(extract_pdf_text(&bytes, "", limits(2)).is_err());
        Ok(())
    }

    #[test]
    fn push_line_length_accounting() -> Result<()> {
        for (page_num, expected) in [(1, "P:Page 1: ab\n"), (10, "P:Page 10: ab\n")] {
            let mut out = Vec::new();
            push_line(&mut out, "P:", page_num, "ab", expected.len())?;
            assert_eq!(String::from_utf8(out)?, expected);
            let mut out = Vec::new();
            assert!(push_line(&mut out, "P:", page_num, "ab", expected.len() - 1).is_err());
            assert!(out.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn stream_input_limit_exact_and_plus_one() -> Result<()> {
        let limit = 1024;
        let data = vec![b'x'; limit + 1];
        let at_limit = read_stream_bounded(
            Box::pin(std::io::Cursor::new(data[..limit].to_vec())),
            limit,
        )
        .await?;
        assert_eq!(at_limit.len(), limit);
        assert!(
            read_stream_bounded(Box::pin(std::io::Cursor::new(data)), limit)
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn file_input_limit_exact_and_plus_one() -> Result<()> {
        let limit = 1024;
        let dir = tempfile::tempdir()?;
        let at_limit = dir.path().join("at_limit.pdf");
        let over_limit = dir.path().join("over_limit.pdf");
        std::fs::write(&at_limit, vec![b'x'; limit])?;
        std::fs::write(&over_limit, vec![b'x'; limit + 1])?;
        assert_eq!(read_file_bounded(&at_limit, limit)?.len(), limit);
        assert!(read_file_bounded(&over_limit, limit).is_err());
        assert!(read_file_bounded(&dir.path().join("missing.pdf"), limit).is_err());
        Ok(())
    }
}
