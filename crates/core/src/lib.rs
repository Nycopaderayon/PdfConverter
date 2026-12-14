//! Conversion engine for pdfword.
//!
//! Four directions are supported:
//!
//! - `PDF -> Word`: text is extracted with Pdfium, grouped into lines and
//!   paragraphs, then written as a `.docx` file with `docx-rs`. An exact-look
//!   mode rasterizes pages instead.
//! - `WPS -> Word`: delegated to LibreOffice, which reads WPS Office and
//!   Microsoft Works (`libwps`) documents.
//! - `Word -> PDF`: delegated to a local LibreOffice installation, which gives
//!   far better layout fidelity than a hand-written renderer.
//! - `WPS -> PDF`: delegated to LibreOffice with the same font-embedding PDF
//!   export filter as `Word -> PDF`.

mod error;
mod libreoffice;
mod pdf_to_docx;
mod pdf_to_docx_visual;
mod text_layout;

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use error::ConversionError;
pub use libreoffice::{
    any_to_format, any_to_pdf, docx_to_pdf, find_soffice, wps_to_docx, wps_to_pdf,
};
pub use pdf_to_docx::{find_pdfium_library_dir, pdf_to_docx};
pub use pdf_to_docx_visual::pdf_to_docx_exact;

/// Default rendering resolution for the exact-look mode.
pub const DEFAULT_EXACT_LOOK_DPI: f32 = 200.0;

/// The requested output format of a conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetFormat {
    /// Convert a PDF into an editable Word document.
    Docx,
    /// Convert a Word document into a PDF.
    Pdf,
    /// Convert a presentation to PowerPoint.
    Pptx,
    /// Convert a spreadsheet to Excel.
    Xlsx,
}

impl TargetFormat {
    pub fn extension(self) -> &'static str {
        match self {
            TargetFormat::Docx => "docx",
            TargetFormat::Pdf => "pdf",
            TargetFormat::Pptx => "pptx",
            TargetFormat::Xlsx => "xlsx",
        }
    }

    pub fn source_extension(self) -> &'static str {
        match self {
            TargetFormat::Docx => "pdf",
            TargetFormat::Pdf => "docx",
            TargetFormat::Pptx => "ppt",
            TargetFormat::Xlsx => "xls",
        }
    }
}

/// How a PDF is turned into a Word document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Fidelity {
    /// Rebuild the document from extracted text. Fully editable, but layout,
    /// images and complex formatting are approximate.
    #[default]
    Editable,
    /// Render every PDF page to an image and place it on a same-sized Word
    /// page. The visual result matches the PDF closely, but it is not editable.
    ExactLook,
}

/// Optional configuration for the conversion engine.
#[derive(Debug, Clone)]
pub struct ConvertOptions {
    /// Explicit path to the LibreOffice executable (otherwise `SOFFICE_PATH` or common paths).
    pub soffice_path: Option<PathBuf>,
    /// Directory containing the Pdfium shared library (otherwise `PDFIUM_PATH`).
    pub pdfium_dir: Option<PathBuf>,
    /// Maximum time a single LibreOffice conversion may run.
    pub timeout: Option<Duration>,
    /// Output strategy for PDF -> Word conversions.
    pub fidelity: Fidelity,
    /// Resolution used to rasterize pages in [`Fidelity::ExactLook`].
    pub exact_look_dpi: f32,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            soffice_path: None,
            pdfium_dir: None,
            timeout: None,
            fidelity: Fidelity::Editable,
            exact_look_dpi: DEFAULT_EXACT_LOOK_DPI,
        }
    }
}

/// Converts `input` into `output`, writing the result to exactly `output`.
pub fn convert(
    input: &Path,
    output: &Path,
    target: TargetFormat,
    options: &ConvertOptions,
) -> Result<(), ConversionError> {
    let ext = input
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    let is_wps = matches!(ext.as_deref(), Some("wps" | "wpt"));

    match target {
        TargetFormat::Docx => {
            if is_wps
                || matches!(
                    ext.as_deref(),
                    Some("doc" | "odt" | "rtf" | "html" | "htm" | "txt")
                )
            {
                let out_dir = output.parent().unwrap_or_else(|| Path::new("."));
                let timeout = options.timeout.unwrap_or(Duration::from_secs(120));
                let produced = any_to_format(
                    input,
                    out_dir,
                    options.soffice_path.as_deref(),
                    timeout,
                    "docx",
                )?;
                if produced != output {
                    std::fs::rename(&produced, output)?;
                }
                return Ok(());
            }

            let pdfium_res = match options.fidelity {
                Fidelity::Editable => pdf_to_docx(input, output, options.pdfium_dir.as_deref()),
                Fidelity::ExactLook => pdf_to_docx_exact(
                    input,
                    output,
                    options.pdfium_dir.as_deref(),
                    options.exact_look_dpi,
                ),
            };

            if let Err(pdfium_err) = pdfium_res {
                // If Pdfium failed (e.g. FormatError or unhandled font), fallback to LibreOffice
                let out_dir = output.parent().unwrap_or_else(|| Path::new("."));
                let timeout = options.timeout.unwrap_or(Duration::from_secs(120));
                let soffice = options.soffice_path.as_deref();
                if let Ok(produced) = any_to_format(input, out_dir, soffice, timeout, "docx") {
                    if produced != output {
                        let _ = std::fs::rename(&produced, output);
                    }
                    return Ok(());
                }
                return Err(pdfium_err);
            }

            Ok(())
        }
        TargetFormat::Pdf => {
            let out_dir = output.parent().unwrap_or_else(|| Path::new("."));
            let timeout = options.timeout.unwrap_or(Duration::from_secs(120));
            let soffice = options.soffice_path.as_deref();
            let produced = any_to_pdf(input, out_dir, soffice, timeout)?;
            if produced != output {
                std::fs::rename(&produced, output)?;
            }
            Ok(())
        }
        TargetFormat::Pptx => {
            let out_dir = output.parent().unwrap_or_else(|| Path::new("."));
            let timeout = options.timeout.unwrap_or(Duration::from_secs(120));
            let soffice = options.soffice_path.as_deref();
            let produced = any_to_format(input, out_dir, soffice, timeout, "pptx")?;
            if produced != output {
                std::fs::rename(&produced, output)?;
            }
            Ok(())
        }
        TargetFormat::Xlsx => {
            let out_dir = output.parent().unwrap_or_else(|| Path::new("."));
            let timeout = options.timeout.unwrap_or(Duration::from_secs(120));
            let soffice = options.soffice_path.as_deref();
            let produced = any_to_format(input, out_dir, soffice, timeout, "xlsx")?;
            if produced != output {
                std::fs::rename(&produced, output)?;
            }
            Ok(())
        }
    }
}

/// Build a native PowerPoint presentation (.pptx) from slide image buffers.
pub fn create_pptx_from_slides(images: &[Vec<u8>], output: &Path) -> Result<(), ConversionError> {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    let file = std::fs::File::create(output).map_err(ConversionError::Io)?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    // 1. [Content_Types].xml
    let mut slide_overrides = String::new();
    for i in 0..images.len() {
        slide_overrides.push_str(&format!(
            r#"<Override PartName="/ppt/slides/slide{}.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slide+xml"/>"#,
            i + 1
        ));
    }
    let content_types = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Default Extension="jpeg" ContentType="image/jpeg"/>
  <Default Extension="jpg" ContentType="image/jpeg"/>
  <Override PartName="/ppt/presentation.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"/>
  {}
</Types>"#,
        slide_overrides
    );
    zip.start_file("[Content_Types].xml", options)
        .map_err(|e| ConversionError::Process(e.to_string()))?;
    zip.write_all(content_types.as_bytes())
        .map_err(ConversionError::Io)?;

    // 2. _rels/.rels
    let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="ppt/presentation.xml"/>
</Relationships>"#;
    zip.start_file("_rels/.rels", options)
        .map_err(|e| ConversionError::Process(e.to_string()))?;
    zip.write_all(rels.as_bytes())
        .map_err(ConversionError::Io)?;

    // 3. ppt/_rels/presentation.xml.rels
    let mut pres_rels_items = String::new();
    for i in 0..images.len() {
        pres_rels_items.push_str(&format!(
            r#"<Relationship Id="rId{}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide{}.xml"/>"#,
            i + 1,
            i + 1
        ));
    }
    let pres_rels = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  {}
</Relationships>"#,
        pres_rels_items
    );
    zip.start_file("ppt/_rels/presentation.xml.rels", options)
        .map_err(|e| ConversionError::Process(e.to_string()))?;
    zip.write_all(pres_rels.as_bytes())
        .map_err(ConversionError::Io)?;

    // 4. ppt/presentation.xml
    let mut sld_id_items = String::new();
    for i in 0..images.len() {
        sld_id_items.push_str(&format!(
            r#"<p:sldId id="{}" r:id="rId{}"/>"#,
            256 + i,
            i + 1
        ));
    }
    let presentation = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" saveSubsetFonts="1">
  <p:sldMasterIdLst/>
  <p:sldIdLst>
    {}
  </p:sldIdLst>
  <p:sldSz cx="9144000" cy="5143500"/>
  <p:notesSz cx="6858000" cy="9144000"/>
</p:presentation>"#,
        sld_id_items
    );
    zip.start_file("ppt/presentation.xml", options)
        .map_err(|e| ConversionError::Process(e.to_string()))?;
    zip.write_all(presentation.as_bytes())
        .map_err(ConversionError::Io)?;

    // 5. Slides and media
    for (i, img_bytes) in images.iter().enumerate() {
        let clean_bytes = if img_bytes.starts_with(b"RIFF")
            && img_bytes.len() > 12
            && &img_bytes[8..12] == b"WEBP"
        {
            if let Ok(dyn_img) = image::load_from_memory(img_bytes) {
                let mut buffer = std::io::Cursor::new(Vec::new());
                if dyn_img
                    .write_to(&mut buffer, image::ImageFormat::Png)
                    .is_ok()
                {
                    buffer.into_inner()
                } else {
                    img_bytes.clone()
                }
            } else {
                img_bytes.clone()
            }
        } else {
            img_bytes.clone()
        };

        let ext = if clean_bytes.starts_with(b"\xFF\xD8\xFF") {
            "jpeg"
        } else {
            "png"
        };
        let media_path = format!("ppt/media/image{}.{ext}", i + 1);
        zip.start_file(&media_path, options)
            .map_err(|e| ConversionError::Process(e.to_string()))?;
        zip.write_all(&clean_bytes).map_err(ConversionError::Io)?;

        let slide_rels = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image{}.{}"/>
</Relationships>"#,
            i + 1,
            ext
        );
        zip.start_file(format!("ppt/slides/_rels/slide{}.xml.rels", i + 1), options)
            .map_err(|e| ConversionError::Process(e.to_string()))?;
        zip.write_all(slide_rels.as_bytes())
            .map_err(ConversionError::Io)?;

        let slide_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:cSld>
    <p:spTree>
      <p:nvGrpSpPr>
        <p:cNvPr id="1" name=""/>
        <p:cNvGrpSpPr/>
        <p:nvPr/>
      </p:nvGrpSpPr>
      <p:grpSpPr/>
      <p:pic>
        <p:nvPicPr>
          <p:cNvPr id="2" name="Slide Image"/>
          <p:cNvPicPr>
            <a:picLocks noChangeAspect="1"/>
          </p:cNvPicPr>
          <p:nvPr/>
        </p:nvPicPr>
        <p:blipFill>
          <a:blip r:embed="rId1"/>
          <a:stretch>
            <a:fillRect/>
          </a:stretch>
        </p:blipFill>
        <p:spPr>
          <a:xfrm>
            <a:off x="0" y="0"/>
            <a:ext cx="9144000" cy="5143500"/>
          </a:xfrm>
          <a:prstGeom prst="rect">
            <a:avLst/>
          </a:prstGeom>
        </p:spPr>
      </p:pic>
    </p:spTree>
  </p:cSld>
</p:sld>"#;
        zip.start_file(format!("ppt/slides/slide{}.xml", i + 1), options)
            .map_err(|e| ConversionError::Process(e.to_string()))?;
        zip.write_all(slide_xml.as_bytes())
            .map_err(ConversionError::Io)?;
    }

    zip.finish()
        .map_err(|e| ConversionError::Process(e.to_string()))?;
    Ok(())
}

/// Combines a list of slide image bytes into a presentation document (PDF, DOCX, or PPTX).
pub fn slides_to_document(
    images: &[Vec<u8>],
    output: &Path,
    target: TargetFormat,
    options: &ConvertOptions,
) -> Result<(), ConversionError> {
    if images.is_empty() {
        return Err(ConversionError::Process(
            "no slide images provided".to_string(),
        ));
    }

    if target == TargetFormat::Pptx {
        return create_pptx_from_slides(images, output);
    }

    // Direct high-performance PDF generation via Pdfium (bypasses LibreOffice and docx packing)
    if target == TargetFormat::Pdf {
        if let Ok(pdfium) = crate::pdf_to_docx::bind_pdfium(options.pdfium_dir.as_deref()) {
            if let Ok(mut doc) = pdfium.create_new_pdf() {
                use pdfium_render::prelude::*;
                let mut success = true;
                for img_bytes in images {
                    if let Ok(dyn_img) = image::load_from_memory(img_bytes) {
                        let w = dyn_img.width() as f32;
                        let h = dyn_img.height() as f32;
                        let page_w = 720.0f32;
                        let page_h = if w > 0.0 { page_w * (h / w) } else { 405.0f32 };
                        if let Ok(mut page) =
                            doc.pages_mut().create_page_at_end(PdfPagePaperSize::Custom(
                                PdfPoints::new(page_w),
                                PdfPoints::new(page_h),
                            ))
                        {
                            let _ = page.objects_mut().create_image_object(
                                PdfPoints::new(0.0),
                                PdfPoints::new(0.0),
                                &dyn_img,
                                Some(PdfPoints::new(page_w)),
                                Some(PdfPoints::new(page_h)),
                            );
                        } else {
                            success = false;
                            break;
                        }
                    } else {
                        success = false;
                        break;
                    }
                }
                if success && doc.save_to_file(output).is_ok() {
                    return Ok(());
                }
            }
        }
    }

    use docx_rs::{
        AlignmentType, Docx, LineSpacing, PageMargin, PageOrientationType, Paragraph, Pic, Run,
    };

    let mut docx = Docx::new()
        .page_size(14400, 8100)
        .page_orient(PageOrientationType::Landscape)
        .page_margin(
            PageMargin::new()
                .top(0)
                .left(0)
                .bottom(0)
                .right(0)
                .header(0)
                .footer(0)
                .gutter(0),
        );

    let display_width_emu = (9_144_000.0 * 0.998) as u32;
    let display_height_emu = (5_143_500.0 * 0.998) as u32;

    for (index, img_bytes) in images.iter().enumerate() {
        let clean_bytes = if img_bytes.starts_with(b"RIFF")
            && img_bytes.len() > 12
            && &img_bytes[8..12] == b"WEBP"
        {
            if let Ok(dyn_img) = image::load_from_memory(img_bytes) {
                let mut buffer = std::io::Cursor::new(Vec::new());
                if dyn_img
                    .write_to(&mut buffer, image::ImageFormat::Jpeg)
                    .is_ok()
                {
                    buffer.into_inner()
                } else {
                    img_bytes.clone()
                }
            } else {
                img_bytes.clone()
            }
        } else {
            img_bytes.clone()
        };

        let pic = Pic::new(&clean_bytes).size(display_width_emu, display_height_emu);
        let paragraph = Paragraph::new()
            .align(AlignmentType::Center)
            .page_break_before(index > 0)
            .line_spacing(LineSpacing::new().before(0).after(0).line(240))
            .add_run(Run::new().size(2).add_image(pic));
        docx = docx.add_paragraph(paragraph);
    }

    let scratch = tempfile::Builder::new()
        .prefix("pdfword-slides-")
        .tempdir()
        .map_err(ConversionError::Io)?;
    let intermediate_docx = scratch.path().join("slides.docx");
    let file = std::fs::File::create(&intermediate_docx).map_err(ConversionError::Io)?;
    docx.build()
        .pack(file)
        .map_err(|error| ConversionError::Docx(error.to_string()))?;

    match target {
        TargetFormat::Docx => {
            std::fs::copy(&intermediate_docx, output).map_err(ConversionError::Io)?;
            Ok(())
        }
        TargetFormat::Pdf => {
            let out_dir = output.parent().unwrap_or_else(|| Path::new("."));
            let timeout = options.timeout.unwrap_or(Duration::from_secs(120));
            let soffice = options.soffice_path.as_deref();
            let produced = docx_to_pdf(&intermediate_docx, out_dir, soffice, timeout)?;
            if produced != output {
                std::fs::rename(&produced, output).map_err(ConversionError::Io)?;
            }
            Ok(())
        }
        TargetFormat::Pptx => {
            let out_dir = output.parent().unwrap_or_else(|| Path::new("."));
            let timeout = options.timeout.unwrap_or(Duration::from_secs(120));
            let soffice = options.soffice_path.as_deref();
            let produced = any_to_format(&intermediate_docx, out_dir, soffice, timeout, "pptx")?;
            if produced != output {
                std::fs::rename(&produced, output).map_err(ConversionError::Io)?;
            }
            Ok(())
        }
        TargetFormat::Xlsx => {
            std::fs::copy(&intermediate_docx, output).map_err(ConversionError::Io)?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_pdf_from_slides() {
        let mut buffer = std::io::Cursor::new(Vec::new());
        let img = image::DynamicImage::new_rgb8(100, 100);
        img.write_to(&mut buffer, image::ImageFormat::Jpeg).unwrap();
        let bytes = buffer.into_inner();

        let temp = tempfile::NamedTempFile::new().unwrap();
        let options = ConvertOptions {
            soffice_path: None,
            pdfium_dir: None,
            timeout: None,
            fidelity: Fidelity::ExactLook,
            exact_look_dpi: 150.0,
        };
        let res = slides_to_document(&[bytes], temp.path(), TargetFormat::Pdf, &options);
        assert!(res.is_ok());
        let len = std::fs::metadata(temp.path()).unwrap().len();
        assert!(len > 100);
    }

    #[test]
    fn test_create_pptx_from_slides() {
        let mut buffer = std::io::Cursor::new(Vec::new());
        let img = image::DynamicImage::new_rgb8(100, 100);
        img.write_to(&mut buffer, image::ImageFormat::Jpeg).unwrap();
        let bytes = buffer.into_inner();

        let temp = tempfile::Builder::new().suffix(".pptx").tempfile().unwrap();
        let options = ConvertOptions::default();
        let res = slides_to_document(&[bytes], temp.path(), TargetFormat::Pptx, &options);
        assert!(res.is_ok());
        let len = std::fs::metadata(temp.path()).unwrap().len();
        assert!(len > 1000);
    }

    #[test]
    fn test_html_to_pdf() {
        let temp_in = tempfile::Builder::new().suffix(".html").tempfile().unwrap();
        std::fs::write(
            temp_in.path(),
            "<html><body><h1>Hello HTML</h1></body></html>",
        )
        .unwrap();
        let temp_out = tempfile::Builder::new().suffix(".pdf").tempfile().unwrap();
        let options = ConvertOptions {
            soffice_path: None,
            pdfium_dir: None,
            timeout: Some(std::time::Duration::from_secs(30)),
            fidelity: Fidelity::ExactLook,
            exact_look_dpi: 150.0,
        };
        let res = convert(temp_in.path(), temp_out.path(), TargetFormat::Pdf, &options);
        println!("HTML to PDF result: {:?}", res);
        assert!(res.is_ok());
    }
}
