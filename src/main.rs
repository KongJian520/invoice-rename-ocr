mod gui;
mod naming;
mod processor;

use clap::Parser;
use naming::NamingRule;
use processor::{BatchItemStatus, process_pdf_paths};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

#[cfg(windows)]
fn detach_console() -> Result<(), std::io::Error> {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleWindow};

    unsafe {
        if GetConsoleWindow().is_null() || FreeConsole() != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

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
    /// 日期格式（支持占位符 YYYY / YY / MM / DD，例如 MMDD 或 YYYY-MM-DD）
    #[arg(long, default_value = "MMDD")]
    date_fmt: String,
    /// 字段分隔符（留空则无分隔）
    #[arg(long, default_value = "-")]
    sep: String,
    /// 去除金额末尾多余的 .00 或 0
    #[arg(long)]
    trim_price: bool,
    /// 打开图形界面
    #[arg(long)]
    gui: bool,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let process_started_at = Instant::now();
    let args = Args::parse();
    if args.gui {
        let startup_probe = gui::StartupProbe::start(process_started_at);
        if let Some(probe) = &startup_probe {
            probe.mark("gui_requested");
        }
        #[cfg(windows)]
        {
            detach_console()?;
            if let Some(probe) = &startup_probe {
                probe.mark("console_detached");
            }
        }
        gui::run(startup_probe);
        return Ok(());
    }

    let mut rule = NamingRule::default();
    rule.date_fmt = args.date_fmt;
    rule.sep = args.sep;
    rule.trim_price = args.trim_price;

    let mut pdfs: Vec<PathBuf> = fs::read_dir(&args.src)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        })
        .collect();
    pdfs.sort();

    let report = process_pdf_paths(
        &pdfs,
        &args.dst,
        args.dry_run,
        args.force_ocr,
        &rule,
        |_, _, _| {},
    )?;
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
            BatchItemStatus::Duplicate(_) => {}
            BatchItemStatus::TargetNameConflict(first) => {
                let target = item
                    .target
                    .as_ref()
                    .and_then(|path| path.file_name())
                    .unwrap_or_default()
                    .to_string_lossy();
                println!(
                    "[目标名冲突/跳过] {name} -> {target}，与 {} 冲突",
                    first.display()
                );
            }
            BatchItemStatus::MissingFields => {
                println!("[跳过/{}] {name} -> 字段未提取完整", item.source_type);
            }
            BatchItemStatus::ProcessingFailure(error) => {
                eprintln!("[处理失败] {name}: {error}");
            }
            BatchItemStatus::RenderFailure(error) => {
                eprintln!("[渲染失败] {name}: {error}");
            }
        }
    }
    for duplicate in &report.duplicates {
        println!(
            "[{}] {} == {}",
            duplicate.kind.label(),
            duplicate.first.display(),
            duplicate.second.display()
        );
    }
    println!(
        "\n统计：成功 {} 个，跳过 {} 个",
        report.successful, report.skipped
    );
    Ok(())
}
