mod gui;

use clap::Parser;
use image::{DynamicImage, Rgb, RgbImage};
use oar_ocr::prelude::*;
use pdfium_render::prelude::*;
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

static DET_MODEL: &[u8] = include_bytes!("../models/pp-ocrv6_small_det.onnx");
static REC_MODEL: &[u8] = include_bytes!("../models/pp-ocrv6_small_rec.onnx");
static DICT: &str = include_str!("../models/ppocrv6_dict.txt");

#[derive(Parser)]
struct Args {
    /// 发票 PDF 所在目录
    #[arg(default_value = "from")]
    src: PathBuf,
    /// 输出目标目录
    #[arg(default_value = "dist")]
    dst: PathBuf,
    /// 仅预览，不执行复制
    #[arg(long)]
    dry_run: bool,
    /// 强制全部走 OCR（跳过文本层）
    #[arg(long)]
    force_ocr: bool,
    /// 打开图形界面
    #[arg(long)]
    gui: bool,
}

static DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"开票日期\s*[:：]?\s*(\d{4})\s*年\s*(\d{1,2})\s*月\s*(\d{1,2})\s*日|开票日期\s*[:：]?\s*(\d{4})-(\d{1,2})-(\d{1,2})",
    )
    .unwrap()
});
static AMOUNT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)[（(]?\s*小写\s*[)）]?\s*[¥￥]?\s*([0-9,]+\.\d{2})|价税合计.*?[¥￥]\s*([0-9,]+\.\d{2})",
    )
    .unwrap()
});
static COMPANY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"名\s*称\s*[:：]\s*([^\s:：]+)").unwrap());
static INVALID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[\\/:*?"<>|\r\n\t]+"#).unwrap());

fn sanitize(s: &str) -> String {
    INVALID_RE
        .replace_all(s, "_")
        .trim_matches([' ', '.', '_'])
        .to_string()
}

fn extract_fields(text: &str) -> (Option<String>, Option<String>, Option<String>) {
    let date = DATE_RE.captures(text).map(|c| {
        if let (Some(y), Some(m), Some(d)) = (c.get(1), c.get(2), c.get(3)) {
            format!(
                "{}-{:02}-{:02}",
                y.as_str(),
                m.as_str().parse::<u32>().unwrap(),
                d.as_str().parse::<u32>().unwrap()
            )
        } else {
            format!(
                "{}-{:02}-{:02}",
                c.get(4).unwrap().as_str(),
                c.get(5).unwrap().as_str().parse::<u32>().unwrap(),
                c.get(6).unwrap().as_str().parse::<u32>().unwrap()
            )
        }
    });

    let amount = AMOUNT_RE.captures_iter(text).last().and_then(|c| {
        c.get(1)
            .or_else(|| c.get(2))
            .map(|m| m.as_str().replace(',', ""))
    });

    let companies: Vec<String> = COMPANY_RE
        .captures_iter(text)
        .filter_map(|c| {
            let s = sanitize(c.get(1)?.as_str());
            (!s.is_empty()).then_some(s)
        })
        .collect();
    let company = companies.get(1).or_else(|| companies.first()).cloned();

    (date, company, amount)
}

/// 仅保留 R 通道并扩回 RGB：红色印章接近白色，黑字保持清晰
fn remove_red_stamp(img: &DynamicImage) -> DynamicImage {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    let mut out = RgbImage::new(w, h);
    for (x, y, px) in rgb.enumerate_pixels() {
        let r = px[0];
        out.put_pixel(x, y, Rgb([r, r, r]));
    }
    DynamicImage::ImageRgb8(out)
}

fn render_first_page(
    pdfium: &Pdfium,
    path: &Path,
) -> Result<DynamicImage, Box<dyn std::error::Error>> {
    let doc = pdfium.load_pdf_from_file(path, None)?;
    let page = doc.pages().first()?;
    let config = PdfRenderConfig::new().set_target_width(2200);
    let bitmap = page.render_with_config(&config)?;
    Ok(bitmap.as_image())
}

fn bind_pdfium() -> Result<Pdfium, Box<dyn std::error::Error>> {
    let exe_dir = std::env::current_exe()?
        .parent()
        .map(Path::to_path_buf)
        .ok_or("无法确定程序所在目录")?;
    let exe_library = Pdfium::pdfium_platform_library_name_at_path(&exe_dir);
    let cwd_library = Pdfium::pdfium_platform_library_name_at_path(Path::new("."));
    let bindings = Pdfium::bind_to_library(exe_library)
        .or_else(|_| Pdfium::bind_to_library(cwd_library))
        .or_else(|_| Pdfium::bind_to_system_library())?;
    Ok(Pdfium::new(bindings))
}

fn unique_target(
    dst_dir: &Path,
    stem: &str,
    ext: &str,
    reserved: &mut HashSet<PathBuf>,
) -> PathBuf {
    let mut candidate = dst_dir.join(format!("{stem}.{ext}"));
    let mut idx = 1;
    while candidate.exists() || reserved.contains(&candidate) {
        candidate = dst_dir.join(format!("{stem}_{idx}.{ext}"));
        idx += 1;
    }
    reserved.insert(candidate.clone());
    candidate
}

#[derive(Clone, Debug)]
pub(crate) enum BatchItemStatus {
    Completed,
    MissingFields,
    RenderFailure(String),
}

#[derive(Clone, Debug)]
pub(crate) struct BatchItemResult {
    pub(crate) source: PathBuf,
    pub(crate) target: Option<PathBuf>,
    pub(crate) source_type: &'static str,
    pub(crate) status: BatchItemStatus,
}

#[derive(Clone, Debug)]
pub(crate) struct BatchReport {
    pub(crate) items: Vec<BatchItemResult>,
    pub(crate) successful: usize,
    pub(crate) skipped: usize,
}

pub(crate) fn process_pdf_paths(
    pdfs: &[PathBuf],
    dst_dir: &Path,
    dry_run: bool,
    force_ocr: bool,
    mut on_progress: impl FnMut(usize, usize, &Path),
) -> Result<BatchReport, Box<dyn std::error::Error>> {
    if !dry_run {
        fs::create_dir_all(dst_dir)?;
    }

    // 懒加载 PDFium 与 OCR（只在真正需要时初始化）
    let mut ocr_ctx: Option<(Pdfium, OAROCR)> = None;
    let mut reserved = HashSet::new();
    let mut items = Vec::with_capacity(pdfs.len());
    let (mut successful, mut skipped) = (0usize, 0usize);

    for (index, path) in pdfs.iter().enumerate() {
        on_progress(index + 1, pdfs.len(), path);
        let mut source_type = "text";
        let mut fields = if force_ocr {
            (None, None, None)
        } else {
            pdf_extract::extract_text(&path)
                .map(|t| extract_fields(&t))
                .unwrap_or((None, None, None))
        };

        if fields.0.is_none() || fields.1.is_none() || fields.2.is_none() {
            source_type = "ocr";
            if ocr_ctx.is_none() {
                let pdfium = bind_pdfium()?;
                let ocr = OAROCRBuilder::new(DET_MODEL, REC_MODEL, "")
                    .character_dict_content(DICT)
                    .build()?;
                ocr_ctx = Some((pdfium, ocr));
            }
            let (pdfium, ocr) = ocr_ctx.as_ref().unwrap();
            match render_first_page(pdfium, &path) {
                Ok(raw_img) => {
                    let clean_img = remove_red_stamp(&raw_img);
                    let pages = ocr.predict(&[clean_img.to_rgb8()])?;
                    let ocr_text = pages
                        .first()
                        .map(|p| p.concatenated_text("\n"))
                        .unwrap_or_default();
                    fields = extract_fields(&ocr_text);
                }
                Err(e) => {
                    items.push(BatchItemResult {
                        source: path.clone(),
                        target: None,
                        source_type,
                        status: BatchItemStatus::RenderFailure(e.to_string()),
                    });
                    skipped += 1;
                    continue;
                }
            }
        }

        let (Some(d), Some(c), Some(a)) = fields else {
            items.push(BatchItemResult {
                source: path.clone(),
                target: None,
                source_type,
                status: BatchItemStatus::MissingFields,
            });
            skipped += 1;
            continue;
        };

        let stem = sanitize(&format!("{d}_{c}_{a}"));
        let target = unique_target(dst_dir, &stem, "pdf", &mut reserved);
        if !dry_run {
            fs::copy(&path, &target)?;
        }
        items.push(BatchItemResult {
            source: path.clone(),
            target: Some(target),
            source_type,
            status: BatchItemStatus::Completed,
        });
        successful += 1;
    }

    Ok(BatchReport {
        items,
        successful,
        skipped,
    })
}

pub(crate) fn copy_preview_results(
    report: &BatchReport,
    dst_dir: &Path,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut targets = HashSet::new();
    for item in &report.items {
        if let Some(target) = &item.target {
            if target.exists() || !targets.insert(target) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("目标文件已存在，请重新预览后再试：{}", target.display()),
                )
                .into());
            }
        }
    }

    fs::create_dir_all(dst_dir)?;
    let mut copied = 0;
    for item in &report.items {
        if let Some(target) = &item.target {
            fs::copy(&item.source, target)?;
            copied += 1;
        }
    }
    Ok(copied)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if args.gui {
        gui::run();
        return Ok(());
    }

    let mut pdfs: Vec<PathBuf> = fs::read_dir(&args.src)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        })
        .collect();
    pdfs.sort();

    let report = process_pdf_paths(&pdfs, &args.dst, args.dry_run, args.force_ocr, |_, _, _| {})?;
    for item in report.items {
        let name = item
            .source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        match item.status {
            BatchItemStatus::Completed => {
                let target = item.target.expect("completed items have a target");
                let target_name = target.file_name().unwrap_or_default().to_string_lossy();
                let action = if args.dry_run { "预览" } else { "完成" };
                println!("[{action}/{}] {name} -> {target_name}", item.source_type);
            }
            BatchItemStatus::MissingFields => {
                println!("[跳过/{}] {name} -> 字段未提取完整", item.source_type);
            }
            BatchItemStatus::RenderFailure(error) => {
                eprintln!("[渲染失败] {name}: {error}");
            }
        }
    }
    println!(
        "\n统计：成功 {} 个，跳过 {} 个",
        report.successful, report.skipped
    );
    Ok(())
}
