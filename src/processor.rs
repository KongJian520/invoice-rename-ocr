use crate::naming::{InvoiceFields, NamingRule, sanitize};
use blake3::Hasher;
use image::{DynamicImage, Rgb, RgbImage};
use oar_ocr::prelude::*;
use pdfium_render::prelude::*;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

static DET_MODEL: &[u8] = include_bytes!("../models/pp-ocrv6_small_det.onnx");
static REC_MODEL: &[u8] = include_bytes!("../models/pp-ocrv6_small_rec.onnx");
static DICT: &str = include_str!("../models/ppocrv6_dict.txt");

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

fn extract_fields(text: &str) -> Option<InvoiceFields> {
    let date_cap = DATE_RE.captures(text)?;
    let (year, month, day) =
        if let (Some(y), Some(m), Some(d)) = (date_cap.get(1), date_cap.get(2), date_cap.get(3)) {
            (
                y.as_str().to_string(),
                format!("{:02}", m.as_str().parse::<u32>().ok()?),
                format!("{:02}", d.as_str().parse::<u32>().ok()?),
            )
        } else {
            (
                date_cap.get(4)?.as_str().to_string(),
                format!("{:02}", date_cap.get(5)?.as_str().parse::<u32>().ok()?),
                format!("{:02}", date_cap.get(6)?.as_str().parse::<u32>().ok()?),
            )
        };

    let amount = AMOUNT_RE.captures_iter(text).last().and_then(|c| {
        c.get(1)
            .or_else(|| c.get(2))
            .map(|m| m.as_str().replace(',', ""))
    })?;

    let companies: Vec<String> = COMPANY_RE
        .captures_iter(text)
        .filter_map(|c| {
            let s = sanitize(c.get(1)?.as_str());
            (!s.is_empty()).then_some(s)
        })
        .collect();
    let issuer_company = companies.get(1).or_else(|| companies.first()).cloned()?;
    let recipient_company = if companies.len() > 1 {
        companies[0].clone()
    } else {
        String::new()
    };

    Some(InvoiceFields {
        year,
        month,
        day,
        issuer_company,
        recipient_company,
        amount,
    })
}

/// 仅保留 R 通道并扩回 RGB：红色印章接近白色，黑字保持清晰。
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
    Ok(bitmap.as_image()?)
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

fn content_hash(path: &Path) -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Hasher::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    Ok(*hasher.finalize().as_bytes())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DuplicateKind {
    SourceFiles,
    ExistingTargets,
    SourceAlreadyInTargets,
    TargetNameConflict,
}

impl DuplicateKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::SourceFiles => "源文件重复",
            Self::ExistingTargets => "目标目录已有重复",
            Self::SourceAlreadyInTargets => "源文件已存在于目标目录",
            Self::TargetNameConflict => "目标文件名冲突",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DuplicatePair {
    pub(crate) first: PathBuf,
    pub(crate) second: PathBuf,
    pub(crate) kind: DuplicateKind,
}

fn scan_existing_targets(
    dst_dir: &Path,
) -> Result<(HashMap<[u8; 32], PathBuf>, Vec<DuplicatePair>), Box<dyn std::error::Error>> {
    let mut first_by_hash = HashMap::new();
    let mut duplicates = Vec::new();
    if !dst_dir.exists() {
        return Ok((first_by_hash, duplicates));
    }

    for entry in fs::read_dir(dst_dir)? {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        let hash = content_hash(&path)?;
        if let Some(first) = first_by_hash.get(&hash) {
            duplicates.push(DuplicatePair {
                first: first.clone(),
                second: path,
                kind: DuplicateKind::ExistingTargets,
            });
        } else {
            first_by_hash.insert(hash, path);
        }
    }
    Ok((first_by_hash, duplicates))
}

#[derive(Clone, Debug)]
pub(crate) enum BatchItemStatus {
    Completed,
    Duplicate(PathBuf),
    TargetNameConflict(PathBuf),
    MissingFields,
    ProcessingFailure(String),
    RenderFailure(String),
}

#[derive(Clone, Debug)]
pub(crate) struct BatchItemResult {
    pub(crate) source: PathBuf,
    pub(crate) target: Option<PathBuf>,
    pub(crate) fields: Option<InvoiceFields>,
    pub(crate) source_type: &'static str,
    pub(crate) status: BatchItemStatus,
}

#[derive(Clone, Debug)]
pub(crate) struct BatchReport {
    pub(crate) items: Vec<BatchItemResult>,
    pub(crate) duplicates: Vec<DuplicatePair>,
    pub(crate) successful: usize,
    pub(crate) skipped: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct BatchUpdate {
    pub(crate) completed: usize,
    pub(crate) total: usize,
    pub(crate) item: Option<BatchItemResult>,
    pub(crate) duplicates: Vec<DuplicatePair>,
}

enum PdfExtraction {
    Fields {
        source_type: &'static str,
        fields: Option<InvoiceFields>,
    },
    RenderFailure(String),
    ProcessingFailure(String),
}

impl BatchReport {
    /// 当用户在 GUI 中调整命名顺序、日期格式或分隔符时，直接基于已提取字段重算目标路径。
    pub(crate) fn recompute_targets(&mut self, rule: &NamingRule, dst_dir: &Path) {
        self.recompute_targets_for(rule, dst_dir, None);
    }

    pub(crate) fn recompute_targets_for(
        &mut self,
        rule: &NamingRule,
        dst_dir: &Path,
        only_sources: Option<&HashSet<PathBuf>>,
    ) {
        let mut reserved = HashMap::new();
        let (mut successful, mut skipped) = (0usize, 0usize);
        let mut target_conflicts = Vec::new();
        self.duplicates.retain(|pair| {
            pair.kind != DuplicateKind::TargetNameConflict
                || only_sources.is_some_and(|sources| {
                    !sources.contains(&pair.first) && !sources.contains(&pair.second)
                })
        });

        if let Some(only_sources) = only_sources {
            for item in &self.items {
                if !only_sources.contains(&item.source)
                    && matches!(item.status, BatchItemStatus::Completed)
                    && let Some(target) = &item.target
                {
                    reserved.insert(target.clone(), item.source.clone());
                }
            }
        }

        for item in &mut self.items {
            if only_sources.is_some_and(|sources| !sources.contains(&item.source)) {
                if matches!(item.status, BatchItemStatus::Completed) {
                    successful += 1;
                } else {
                    skipped += 1;
                }
                continue;
            }
            if matches!(
                item.status,
                BatchItemStatus::ProcessingFailure(_)
                    | BatchItemStatus::RenderFailure(_)
                    | BatchItemStatus::Duplicate(_)
            ) {
                item.target = None;
                skipped += 1;
                continue;
            }
            let Some(fields) = &item.fields else {
                item.target = None;
                item.status = BatchItemStatus::MissingFields;
                skipped += 1;
                continue;
            };
            let Some(stem) = rule.build_stem(fields) else {
                item.target = None;
                item.status = BatchItemStatus::MissingFields;
                skipped += 1;
                continue;
            };

            let target = dst_dir.join(format!("{stem}.pdf"));
            if target.exists() {
                item.target = Some(target.clone());
                item.status = BatchItemStatus::TargetNameConflict(target.clone());
                target_conflicts.push(DuplicatePair {
                    first: target,
                    second: item.source.clone(),
                    kind: DuplicateKind::TargetNameConflict,
                });
                skipped += 1;
                continue;
            }
            if let Some(first) = reserved.get(&target) {
                item.target = Some(target);
                item.status = BatchItemStatus::TargetNameConflict(first.clone());
                target_conflicts.push(DuplicatePair {
                    first: first.clone(),
                    second: item.source.clone(),
                    kind: DuplicateKind::TargetNameConflict,
                });
                skipped += 1;
                continue;
            }
            reserved.insert(target.clone(), item.source.clone());
            item.target = Some(target);
            item.status = BatchItemStatus::Completed;
            successful += 1;
        }
        self.duplicates.extend(target_conflicts);
        self.successful = successful;
        self.skipped = skipped;
    }

    pub(crate) fn total_amount(&self) -> f64 {
        self.items
            .iter()
            .filter(|i| matches!(i.status, BatchItemStatus::Completed))
            .filter_map(|i| i.fields.as_ref()?.amount.parse::<f64>().ok())
            .sum()
    }
}

pub(crate) fn process_pdf_paths(
    pdfs: &[PathBuf],
    dst_dir: &Path,
    dry_run: bool,
    force_ocr: bool,
    rule: &NamingRule,
    mut on_progress: impl FnMut(usize, usize, &Path),
) -> Result<BatchReport, Box<dyn std::error::Error>> {
    process_pdf_paths_with_updates(pdfs, dst_dir, dry_run, force_ocr, rule, |update| {
        if let Some(item) = update.item {
            on_progress(update.completed, update.total, &item.source);
        }
    })
}

pub(crate) fn process_pdf_paths_with_updates(
    pdfs: &[PathBuf],
    dst_dir: &Path,
    dry_run: bool,
    force_ocr: bool,
    rule: &NamingRule,
    mut on_update: impl FnMut(BatchUpdate),
) -> Result<BatchReport, Box<dyn std::error::Error>> {
    if !dry_run {
        fs::create_dir_all(dst_dir)?;
    }

    let (known_hashes, mut duplicates) = scan_existing_targets(dst_dir)?;
    let total = pdfs.len();
    if !duplicates.is_empty() || pdfs.is_empty() {
        on_update(BatchUpdate {
            completed: 0,
            total,
            item: None,
            duplicates: duplicates.clone(),
        });
    }

    let mut items: Vec<Option<BatchItemResult>> = (0..total).map(|_| None).collect();
    let mut source_hashes: HashMap<[u8; 32], PathBuf> = HashMap::new();
    let mut unique_inputs = Vec::new();
    let mut completed = 0usize;

    for (index, path) in pdfs.iter().enumerate() {
        let hash = match content_hash(path) {
            Ok(hash) => hash,
            Err(error) => {
                let item = BatchItemResult {
                    source: path.clone(),
                    target: None,
                    fields: None,
                    source_type: "hash",
                    status: BatchItemStatus::ProcessingFailure(format!(
                        "无法计算文件哈希：{error}"
                    )),
                };
                items[index] = Some(item.clone());
                completed += 1;
                on_update(BatchUpdate {
                    completed,
                    total,
                    item: Some(item),
                    duplicates: Vec::new(),
                });
                continue;
            }
        };

        if let Some(first) = source_hashes.get(&hash) {
            let pair = DuplicatePair {
                first: first.clone(),
                second: path.clone(),
                kind: DuplicateKind::SourceFiles,
            };
            duplicates.push(pair.clone());
            let item = BatchItemResult {
                source: path.clone(),
                target: None,
                fields: None,
                source_type: "hash",
                status: BatchItemStatus::Duplicate(first.clone()),
            };
            items[index] = Some(item.clone());
            completed += 1;
            on_update(BatchUpdate {
                completed,
                total,
                item: Some(item),
                duplicates: vec![pair],
            });
            continue;
        }
        source_hashes.insert(hash, path.clone());

        if let Some(existing_target) = known_hashes.get(&hash) {
            let pair = DuplicatePair {
                first: existing_target.clone(),
                second: path.clone(),
                kind: DuplicateKind::SourceAlreadyInTargets,
            };
            duplicates.push(pair.clone());
            let item = BatchItemResult {
                source: path.clone(),
                target: None,
                fields: None,
                source_type: "hash",
                status: BatchItemStatus::Duplicate(existing_target.clone()),
            };
            items[index] = Some(item.clone());
            completed += 1;
            on_update(BatchUpdate {
                completed,
                total,
                item: Some(item),
                duplicates: vec![pair],
            });
            continue;
        }
        unique_inputs.push((index, path.clone()));
    }

    const MAX_OCR_WORKERS: usize = 2;
    if !unique_inputs.is_empty() {
        let worker_count = unique_inputs.len().min(MAX_OCR_WORKERS);
        let next_input = AtomicUsize::new(0);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
            for _ in 0..worker_count {
                let sender = sender.clone();
                let inputs = &unique_inputs;
                let next_input = &next_input;
                scope.spawn(move || {
                    let mut ocr_context = None;
                    let mut ocr_error = None;
                    loop {
                        let input_index = next_input.fetch_add(1, Ordering::Relaxed);
                        let Some((source_index, path)) = inputs.get(input_index) else {
                            break;
                        };
                        let result =
                            extract_pdf_fields(path, force_ocr, &mut ocr_context, &mut ocr_error);
                        if sender.send((*source_index, result)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(sender);

            for _ in 0..unique_inputs.len() {
                let (index, extraction) = receiver.recv()?;
                let path = &pdfs[index];
                let item = match extraction {
                    PdfExtraction::RenderFailure(error) => BatchItemResult {
                        source: path.clone(),
                        target: None,
                        fields: None,
                        source_type: "ocr",
                        status: BatchItemStatus::RenderFailure(error),
                    },
                    PdfExtraction::ProcessingFailure(error) => BatchItemResult {
                        source: path.clone(),
                        target: None,
                        fields: None,
                        source_type: "ocr",
                        status: BatchItemStatus::ProcessingFailure(error),
                    },
                    PdfExtraction::Fields {
                        source_type,
                        fields: None,
                    } => BatchItemResult {
                        source: path.clone(),
                        target: None,
                        fields: None,
                        source_type,
                        status: BatchItemStatus::MissingFields,
                    },
                    PdfExtraction::Fields {
                        source_type,
                        fields: Some(fields),
                    } => {
                        let Some(stem) = rule.build_stem(&fields) else {
                            let item = BatchItemResult {
                                source: path.clone(),
                                target: None,
                                fields: Some(fields),
                                source_type,
                                status: BatchItemStatus::MissingFields,
                            };
                            items[index] = Some(item.clone());
                            completed += 1;
                            on_update(BatchUpdate {
                                completed,
                                total,
                                item: Some(item.clone()),
                                duplicates: Vec::new(),
                            });
                            continue;
                        };
                        BatchItemResult {
                            source: path.clone(),
                            target: Some(dst_dir.join(format!("{stem}.pdf"))),
                            fields: Some(fields),
                            source_type,
                            status: BatchItemStatus::Completed,
                        }
                    }
                };
                items[index] = Some(item.clone());
                completed += 1;
                on_update(BatchUpdate {
                    completed,
                    total,
                    item: Some(item),
                    duplicates: Vec::new(),
                });
            }
            Ok(())
        })?;
    }

    let items = items.into_iter().flatten().collect::<Vec<_>>();
    let successful = items
        .iter()
        .filter(|item| matches!(item.status, BatchItemStatus::Completed))
        .count();
    let mut report = BatchReport {
        items,
        duplicates,
        successful,
        skipped: total - successful,
    };
    report.recompute_targets(rule, dst_dir);
    if !dry_run {
        copy_preview_results(&report, dst_dir)?;
    }
    Ok(report)
}

fn extract_pdf_fields(
    path: &Path,
    force_ocr: bool,
    ocr_context: &mut Option<(Pdfium, OAROCR)>,
    ocr_error: &mut Option<String>,
) -> PdfExtraction {
    let text_fields = if force_ocr {
        None
    } else {
        pdf_extract::extract_text(path)
            .ok()
            .and_then(|text| extract_fields(&text))
    };
    if text_fields.is_some() {
        return PdfExtraction::Fields {
            source_type: "text",
            fields: text_fields,
        };
    }

    if let Some(error) = ocr_error {
        return PdfExtraction::ProcessingFailure(error.clone());
    }
    if ocr_context.is_none() {
        let initialized = match bind_pdfium() {
            Ok(pdfium) => OAROCRBuilder::new(DET_MODEL, REC_MODEL, "")
                .character_dict_content(DICT)
                .build()
                .map(|ocr| (pdfium, ocr))
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        match initialized {
            Ok(context) => *ocr_context = Some(context),
            Err(error) => {
                *ocr_error = Some(error.clone());
                return PdfExtraction::ProcessingFailure(error);
            }
        }
    }

    let Some((pdfium, ocr)) = ocr_context.as_ref() else {
        return PdfExtraction::ProcessingFailure("OCR 初始化失败".to_string());
    };
    let raw_img = match render_first_page(pdfium, path) {
        Ok(image) => image,
        Err(error) => return PdfExtraction::RenderFailure(error.to_string()),
    };
    let clean_img = remove_red_stamp(&raw_img);
    match ocr.predict(&[clean_img.to_rgb8()]) {
        Ok(pages) => {
            let ocr_text = pages
                .first()
                .map(|page| page.concatenated_text("\n"))
                .unwrap_or_default();
            PdfExtraction::Fields {
                source_type: "ocr",
                fields: extract_fields(&ocr_text),
            }
        }
        Err(error) => PdfExtraction::ProcessingFailure(error.to_string()),
    }
}

pub(crate) fn copy_preview_results(
    report: &BatchReport,
    dst_dir: &Path,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut targets = HashSet::new();
    let (known_hashes, _) = scan_existing_targets(dst_dir)?;
    let mut source_hashes: HashMap<[u8; 32], PathBuf> = HashMap::new();
    for item in &report.items {
        if !matches!(item.status, BatchItemStatus::Completed) {
            continue;
        }
        if let Some(target) = &item.target {
            if target.exists() || !targets.insert(target) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("目标文件已存在，请重新预览后再试：{}", target.display()),
                )
                .into());
            }
            let hash = content_hash(&item.source)?;
            if let Some(first) = known_hashes.get(&hash).or_else(|| source_hashes.get(&hash)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "检测到重复内容，未复制文件：{} 与 {}",
                        first.display(),
                        item.source.display()
                    ),
                )
                .into());
            }
            source_hashes.insert(hash, item.source.clone());
        }
    }

    fs::create_dir_all(dst_dir)?;
    let mut copied = 0;
    for item in &report.items {
        if matches!(item.status, BatchItemStatus::Completed)
            && let Some(target) = &item.target
        {
            fs::copy(&item.source, target)?;
            copied += 1;
        }
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn refreshing_subset_reports_name_conflicts_and_preserves_other_targets() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let output_dir = std::env::temp_dir().join(format!(
            "invoice-rename-ocr-name-conflict-test-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&output_dir).unwrap();
        let fields = InvoiceFields {
            year: "2026".to_string(),
            month: "12".to_string(),
            day: "03".to_string(),
            issuer_company: "issuer".to_string(),
            recipient_company: "recipient".to_string(),
            amount: "100.00".to_string(),
        };
        let rule = NamingRule::default();
        let stem = rule.build_stem(&fields).unwrap();
        let first_source = PathBuf::from("first.pdf");
        let duplicate_source = PathBuf::from("duplicate.pdf");
        let preserved_target = output_dir.join(format!("{stem}.pdf"));
        let mut report = BatchReport {
            items: vec![
                BatchItemResult {
                    source: first_source,
                    target: Some(preserved_target.clone()),
                    fields: Some(fields.clone()),
                    source_type: "text",
                    status: BatchItemStatus::Completed,
                },
                BatchItemResult {
                    source: duplicate_source.clone(),
                    target: None,
                    fields: Some(fields),
                    source_type: "text",
                    status: BatchItemStatus::Completed,
                },
            ],
            duplicates: Vec::new(),
            successful: 2,
            skipped: 0,
        };

        report.recompute_targets_for(&rule, &output_dir, Some(&HashSet::from([duplicate_source])));

        assert_eq!(report.items[0].target.as_ref(), Some(&preserved_target));
        assert_eq!(report.items[1].target.as_ref(), Some(&preserved_target));
        assert!(matches!(
            report.items[1].status,
            BatchItemStatus::TargetNameConflict(_)
        ));
        assert_eq!(report.successful, 1);
        assert_eq!(report.skipped, 1);
        assert!(report.duplicates.iter().any(|pair| {
            pair.kind == DuplicateKind::TargetNameConflict
                && pair.first == PathBuf::from("first.pdf")
                && pair.second == PathBuf::from("duplicate.pdf")
        }));
        fs::remove_dir_all(output_dir).unwrap();
    }

    #[test]
    fn existing_different_content_at_target_name_is_reported_and_not_overwritten() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "invoice-rename-ocr-existing-name-conflict-test-{}-{unique}",
            std::process::id()
        ));
        let source = root.join("source.pdf");
        let output_dir = root.join("target");
        fs::create_dir_all(&output_dir).unwrap();
        fs::write(&source, b"new source content").unwrap();

        let fields = InvoiceFields {
            year: "2026".to_string(),
            month: "12".to_string(),
            day: "03".to_string(),
            issuer_company: "issuer".to_string(),
            recipient_company: "recipient".to_string(),
            amount: "100.00".to_string(),
        };
        let rule = NamingRule::default();
        let target = output_dir.join(format!("{}.pdf", rule.build_stem(&fields).unwrap()));
        fs::write(&target, b"existing different content").unwrap();
        let mut report = BatchReport {
            items: vec![BatchItemResult {
                source: source.clone(),
                target: None,
                fields: Some(fields),
                source_type: "text",
                status: BatchItemStatus::Completed,
            }],
            duplicates: Vec::new(),
            successful: 1,
            skipped: 0,
        };

        report.recompute_targets(&rule, &output_dir);
        assert!(matches!(
            report.items[0].status,
            BatchItemStatus::TargetNameConflict(ref path) if path == &target
        ));
        assert_eq!(report.successful, 0);
        assert_eq!(report.skipped, 1);
        assert_eq!(copy_preview_results(&report, &output_dir).unwrap(), 0);
        assert_eq!(fs::read(&target).unwrap(), b"existing different content");
        assert!(report.duplicates.iter().any(|pair| {
            pair.kind == DuplicateKind::TargetNameConflict
                && pair.first == target
                && pair.second == source
        }));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scans_duplicate_files_in_target_directory() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "invoice-rename-ocr-duplicate-test-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("first.pdf"), b"same PDF content").unwrap();
        fs::write(directory.join("duplicate.bin"), b"same PDF content").unwrap();
        fs::write(directory.join("different.pdf"), b"different content").unwrap();

        let (known, duplicates) = scan_existing_targets(&directory).unwrap();

        assert_eq!(known.len(), 2);
        assert_eq!(duplicates.len(), 1);
        assert_eq!(duplicates[0].kind, DuplicateKind::ExistingTargets);
        let names = [
            duplicates[0].first.file_name().unwrap().to_string_lossy(),
            duplicates[0].second.file_name().unwrap().to_string_lossy(),
        ];
        assert!(names.contains(&"first.pdf".into()));
        assert!(names.contains(&"duplicate.bin".into()));

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn skips_source_files_already_present_in_target_directory() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "invoice-rename-ocr-source-duplicate-test-{}-{unique}",
            std::process::id()
        ));
        let source_dir = root.join("source");
        let target_dir = root.join("target");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let content = b"duplicate content, intentionally not a valid PDF";
        let first = source_dir.join("first.pdf");
        let second = source_dir.join("second.pdf");
        fs::write(&first, content).unwrap();
        fs::write(&second, content).unwrap();
        fs::write(target_dir.join("already-there.pdf"), content).unwrap();

        let rule = NamingRule::default();
        let mut updates = Vec::new();
        let report = process_pdf_paths_with_updates(
            &[first, second],
            &target_dir,
            true,
            false,
            &rule,
            |update| updates.push(update),
        )
        .unwrap();

        assert_eq!(updates.len(), 2);
        assert_eq!(
            updates
                .iter()
                .map(|update| update.completed)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(updates.iter().all(|update| {
            update
                .item
                .as_ref()
                .is_some_and(|item| matches!(item.status, BatchItemStatus::Duplicate(_)))
        }));
        assert_eq!(report.successful, 0);
        assert_eq!(report.skipped, 2);
        assert_eq!(report.duplicates.len(), 2);
        assert!(
            report
                .duplicates
                .iter()
                .any(|pair| pair.kind == DuplicateKind::SourceAlreadyInTargets)
        );
        assert!(
            report
                .duplicates
                .iter()
                .any(|pair| pair.kind == DuplicateKind::SourceFiles)
        );
        assert!(
            report
                .items
                .iter()
                .all(|item| matches!(item.status, BatchItemStatus::Duplicate(_)))
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn extracts_buyer_and_seller_companies_in_invoice_order() {
        let text =
            "开票日期：2026年12月3日\n购买方 名称：收票公司\n销售方 名称：开票公司\n小写 100.00";

        let fields = extract_fields(text).unwrap();

        assert_eq!(fields.recipient_company, "收票公司");
        assert_eq!(fields.issuer_company, "开票公司");
    }

    #[test]
    fn refuses_copy_if_content_becomes_duplicate_after_preview() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "invoice-rename-ocr-copy-duplicate-test-{}-{unique}",
            std::process::id()
        ));
        let source_dir = root.join("source");
        let target_dir = root.join("target");
        fs::create_dir_all(&source_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let content = b"same content after preview";
        let source = source_dir.join("source.pdf");
        let target = target_dir.join("renamed.pdf");
        fs::write(&source, content).unwrap();
        fs::write(target_dir.join("new-duplicate.pdf"), content).unwrap();
        let report = BatchReport {
            items: vec![BatchItemResult {
                source,
                target: Some(target.clone()),
                fields: None,
                source_type: "text",
                status: BatchItemStatus::Completed,
            }],
            duplicates: Vec::new(),
            successful: 1,
            skipped: 0,
        };

        let result = copy_preview_results(&report, &target_dir);

        assert!(result.is_err());
        assert!(!target.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
