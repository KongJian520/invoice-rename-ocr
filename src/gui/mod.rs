mod components;
mod theme;

use crate::gui::components::{ToastItem, ToastKind, badge, format_file_size, toast_card};
use crate::gui::theme::Palette;
use crate::naming::{FieldKind, NamingRule};
use crate::processor::{
    BatchItemStatus, BatchReport, BatchUpdate, copy_preview_results, process_pdf_paths_with_updates,
};
use gpui::{
    App, AppContext, Context, Entity, PathPromptOptions, Render, Subscription, Window,
    WindowOptions, div, prelude::*, px, rgb,
};
use gpui_base::input::{Input, InputEvent, InputState};
use gpui_base::{Button, Root, h_flex, v_flex};
use gpui_platform::application;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffFilter {
    All,
    Ok,
    Issue,
}

type PreviewProgress = (u64, BatchUpdate);

struct StartupProbeInner {
    started: Instant,
    log: Mutex<std::fs::File>,
    first_render_logged: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct StartupProbe(Arc<StartupProbeInner>);

impl StartupProbe {
    pub(crate) fn start(started: Instant) -> Option<Self> {
        if std::env::var_os("INVOICE_RENAME_OCR_STARTUP_TRACE").as_deref()
            != Some(std::ffi::OsStr::new("1"))
        {
            return None;
        }

        let path = std::env::temp_dir().join(format!(
            "invoice-rename-ocr-startup-{}.log",
            std::process::id()
        ));
        let log = match OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&path)
        {
            Ok(log) => log,
            Err(error) => {
                eprintln!("无法创建启动探针日志 {}：{error}", path.display());
                return None;
            }
        };
        let probe = Self(Arc::new(StartupProbeInner {
            started,
            log: Mutex::new(log),
            first_render_logged: AtomicBool::new(false),
        }));
        probe.write_at(Duration::ZERO, "process_start");
        probe.mark("arguments_parsed");
        eprintln!("启动探针日志：{}", path.display());
        Some(probe)
    }

    pub(crate) fn mark(&self, phase: &str) {
        self.write_at(self.0.started.elapsed(), phase);
    }

    fn mark_first_render(&self) {
        if !self.0.first_render_logged.swap(true, Ordering::Relaxed) {
            self.mark("first_render_tree_built");
        }
    }

    fn write_at(&self, elapsed: Duration, phase: &str) {
        let mut log = match self.0.log.lock() {
            Ok(log) => log,
            Err(error) => {
                eprintln!("启动探针日志锁定失败：{error}");
                return;
            }
        };
        if let Err(error) =
            writeln!(log, "{:>10} us  {phase}", elapsed.as_micros()).and_then(|()| log.flush())
        {
            eprintln!("写入启动探针日志失败：{error}");
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct GuiPreferences {
    output_dir: Option<PathBuf>,
    force_ocr: bool,
    dark_mode: bool,
    rule: NamingRule,
}

impl Default for GuiPreferences {
    fn default() -> Self {
        Self {
            output_dir: None,
            force_ocr: false,
            dark_mode: true,
            rule: NamingRule::default(),
        }
    }
}

fn preferences_path() -> io::Result<PathBuf> {
    #[cfg(windows)]
    let config_dir = std::env::var_os("APPDATA").map(PathBuf::from).or_else(|| {
        std::env::var_os("USERPROFILE")
            .map(|home| PathBuf::from(home).join("AppData").join("Roaming"))
    });

    #[cfg(not(windows))]
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));

    config_dir
        .map(|dir| dir.join("Invoice Rename OCR").join("preferences.json"))
        .ok_or_else(|| io::Error::other("无法确定用户配置目录"))
}

fn load_preferences() -> (GuiPreferences, Option<String>) {
    let path = match preferences_path() {
        Ok(path) => path,
        Err(error) => return (GuiPreferences::default(), Some(error.to_string())),
    };
    match fs::read_to_string(path) {
        Ok(contents) => match serde_json::from_str(&contents) {
            Ok(preferences) => (preferences, None),
            Err(error) => (
                GuiPreferences::default(),
                Some(format!("偏好文件格式无效：{error}")),
            ),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => (GuiPreferences::default(), None),
        Err(error) => (GuiPreferences::default(), Some(error.to_string())),
    }
}

fn write_preferences(preferences: &GuiPreferences) -> Result<(), String> {
    let path = preferences_path().map_err(|error| error.to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "无法确定偏好文件目录".to_string())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let contents = serde_json::to_vec_pretty(preferences).map_err(|error| error.to_string())?;
    let temporary_path = path.with_extension("json.tmp");
    fs::write(&temporary_path, contents).map_err(|error| error.to_string())?;
    if let Err(error) = fs::rename(&temporary_path, &path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error.to_string());
    }
    Ok(())
}

struct InvoiceRenameApp {
    selected_files: Vec<PathBuf>,
    output_dir: PathBuf,
    force_ocr: bool,
    dark_mode: bool,
    busy: bool,
    copied: bool,
    filter: DiffFilter,
    rule: NamingRule,
    date_fmt_input: Entity<InputState>,
    sep_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
    status: String,
    toasts: Vec<ToastItem>,
    next_toast_id: u64,
    duplicate_toast_id: Option<u64>,
    preferences_error_toast_id: Option<u64>,
    preview: Option<BatchReport>,
    preview_generation: u64,
    startup_probe: Option<StartupProbe>,
}

impl InvoiceRenameApp {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        startup_probe: Option<StartupProbe>,
    ) -> Self {
        let working_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let (preferences, load_error) = load_preferences();
        if let Some(probe) = &startup_probe {
            probe.mark("preferences_loaded");
        }
        let default_rule = preferences.rule.clone();

        let date_fmt_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("如 YYYY-MM-DD")
                .default_value(default_rule.date_fmt.clone())
        });
        let sep_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空无分隔")
                .default_value(default_rule.sep.clone())
        });

        let date_sub = cx.subscribe(&date_fmt_input, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.rule.date_fmt = state.read(cx).value().to_string();
                this.on_rule_changed(cx);
            }
        });
        let sep_sub = cx.subscribe(&sep_input, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.rule.sep = state.read(cx).value().to_string();
                this.on_rule_changed(cx);
            }
        });

        let (toasts, next_toast_id, preferences_error_toast_id) = if let Some(error) = load_error {
            (
                vec![ToastItem {
                    id: 1,
                    kind: ToastKind::Error,
                    message: format!("无法读取偏好设置，已使用默认值：{error}"),
                }],
                2,
                Some(1),
            )
        } else {
            (Vec::new(), 1, None)
        };

        let app = Self {
            selected_files: Vec::new(),
            output_dir: preferences
                .output_dir
                .unwrap_or_else(|| working_dir.join("dist")),
            force_ocr: preferences.force_ocr,
            dark_mode: preferences.dark_mode,
            busy: false,
            copied: false,
            filter: DiffFilter::All,
            rule: default_rule,
            date_fmt_input,
            sep_input,
            _subscriptions: vec![date_sub, sep_sub],
            status: "请选择要处理的 PDF 文件；命名规则支持自由排序与自定义日期格式。".to_string(),
            toasts,
            next_toast_id,
            duplicate_toast_id: None,
            preferences_error_toast_id,
            preview: None,
            preview_generation: 0,
            startup_probe,
        };
        if let Some(probe) = &app.startup_probe {
            probe.mark("app_state_created");
        }
        app
    }

    fn on_rule_changed(&mut self, cx: &mut Context<Self>) {
        self.copied = false;
        if let Some(report) = &mut self.preview {
            report.recompute_targets(&self.rule, &self.output_dir);
        }
        self.save_preferences(cx);
        cx.notify();
    }

    fn save_preferences(&mut self, cx: &mut Context<Self>) {
        let preferences = GuiPreferences {
            output_dir: Some(self.output_dir.clone()),
            force_ocr: self.force_ocr,
            dark_mode: self.dark_mode,
            rule: self.rule.clone(),
        };
        match write_preferences(&preferences) {
            Ok(()) => {
                if let Some(id) = self.preferences_error_toast_id.take() {
                    self.dismiss_toast(id, cx);
                }
            }
            Err(error) if self.preferences_error_toast_id.is_none() => {
                let id = self.push_toast(
                    ToastKind::Error,
                    format!("无法自动保存偏好设置：{error}"),
                    cx,
                );
                self.preferences_error_toast_id = Some(id);
            }
            Err(_) => {}
        }
    }

    /// 推送 Toast：Error 类型**不会**自动关闭，必须由用户手动点击 `×`。
    fn push_toast(
        &mut self,
        kind: ToastKind,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        self.toasts.push(ToastItem {
            id,
            kind,
            message: message.into(),
        });
        cx.notify();

        if kind != ToastKind::Error {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(2600))
                    .await;
                let _ = this.update(cx, |app, cx| {
                    app.dismiss_toast(id, cx);
                });
            })
            .detach();
        }
        id
    }

    fn dismiss_toast(&mut self, id: u64, cx: &mut Context<Self>) {
        let before = self.toasts.len();
        self.toasts.retain(|t| t.id != id);
        if self.duplicate_toast_id == Some(id) {
            self.duplicate_toast_id = None;
        }
        if self.preferences_error_toast_id == Some(id) {
            self.preferences_error_toast_id = None;
        }
        if self.toasts.len() != before {
            cx.notify();
        }
    }

    fn clear_duplicate_toast(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.duplicate_toast_id.take() {
            self.dismiss_toast(id, cx);
        }
    }

    fn refresh_duplicate_toast(&mut self, cx: &mut Context<Self>) {
        self.clear_duplicate_toast(cx);
        let Some(details) = self.preview.as_ref().and_then(|report| {
            (!report.duplicates.is_empty()).then(|| {
                report
                    .duplicates
                    .iter()
                    .map(|pair| {
                        format!(
                            "[{}] {} == {}",
                            pair.kind.label(),
                            pair.first.display(),
                            pair.second.display()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }) else {
            return;
        };
        self.duplicate_toast_id = Some(self.push_toast(
            ToastKind::Error,
            format!("检测到重复文件或目标名冲突，相关项目已跳过：\n{details}"),
            cx,
        ));
    }

    fn start_progress_updates(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        only_sources: Option<HashSet<PathBuf>>,
    ) -> (u64, async_channel::Sender<PreviewProgress>) {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        let generation = self.preview_generation;
        let (sender, receiver) = async_channel::unbounded::<PreviewProgress>();
        let view = cx.entity();
        cx.spawn_in(window, async move |_, window| {
            while let Ok((job, update)) = receiver.recv().await {
                let _ = window.update(|_, cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.busy && this.preview_generation == job {
                            let report = this.preview.get_or_insert_with(|| BatchReport {
                                items: Vec::new(),
                                duplicates: Vec::new(),
                                successful: 0,
                                skipped: 0,
                            });
                            for duplicate in update.duplicates {
                                if !report.duplicates.iter().any(|existing| {
                                    existing.kind == duplicate.kind
                                        && existing.first == duplicate.first
                                        && existing.second == duplicate.second
                                }) {
                                    report.duplicates.push(duplicate);
                                }
                            }
                            if let Some(item) = update.item {
                                report
                                    .items
                                    .retain(|existing| existing.source != item.source);
                                report.items.push(item.clone());
                                report.items.sort_by_key(|item| {
                                    this.selected_files
                                        .iter()
                                        .position(|source| source == &item.source)
                                        .unwrap_or(usize::MAX)
                                });
                                let file_name = item
                                    .source
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy();
                                this.status = format!(
                                    "识别进度 {}/{}，刚完成：{file_name}",
                                    update.completed, update.total
                                );
                            } else {
                                this.status = "正在检查重复文件…".to_string();
                            }
                            if let Some(sources) = &only_sources {
                                report.recompute_targets_for(
                                    &this.rule,
                                    &this.output_dir,
                                    Some(sources),
                                );
                            } else {
                                report.recompute_targets(&this.rule, &this.output_dir);
                            }
                            cx.notify();
                        }
                    });
                });
            }
        })
        .detach();
        (generation, sender)
    }

    fn remove_file(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let mut affected_duplicates = HashSet::new();
        if let Some(report) = &self.preview {
            let mut pending = vec![path.to_path_buf()];
            while let Some(first) = pending.pop() {
                for pair in report.duplicates.iter().filter(|pair| {
                    pair.kind == crate::processor::DuplicateKind::SourceFiles && pair.first == first
                }) {
                    if affected_duplicates.insert(pair.second.clone()) {
                        pending.push(pair.second.clone());
                    }
                }
            }
        }
        affected_duplicates.retain(|file| file != path && self.selected_files.contains(file));

        self.selected_files.retain(|p| p != path);
        self.copied = false;
        if !affected_duplicates.is_empty() {
            self.clear_duplicate_toast(cx);
            if let Some(report) = &mut self.preview {
                report.items.retain(|item| {
                    item.source != path && !affected_duplicates.contains(&item.source)
                });
                report.duplicates.retain(|pair| {
                    pair.kind == crate::processor::DuplicateKind::ExistingTargets
                        || (pair.first != path
                            && pair.second != path
                            && !affected_duplicates.contains(&pair.first)
                            && !affected_duplicates.contains(&pair.second))
                });
            }
            self.start_duplicate_refresh(affected_duplicates, window, cx);
            return;
        }

        let is_duplicate_item = self.preview.as_ref().is_some_and(|report| {
            report.items.iter().any(|item| {
                item.source == path
                    && matches!(
                        item.status,
                        BatchItemStatus::Duplicate(_) | BatchItemStatus::TargetNameConflict(_)
                    )
            })
        });
        if is_duplicate_item {
            if let Some(report) = &mut self.preview {
                report.items.retain(|item| item.source != path);
                report
                    .duplicates
                    .retain(|pair| pair.first != path && pair.second != path);
                report.recompute_targets(&self.rule, &self.output_dir);
            }
            self.refresh_duplicate_toast(cx);
        } else if let Some(report) = &mut self.preview {
            report.items.retain(|item| item.source != path);
            report.recompute_targets(&self.rule, &self.output_dir);
        }
        if self.selected_files.is_empty() {
            self.status = "列表已清空，请重新选择 PDF 文件。".to_string();
        } else if is_duplicate_item {
            self.status = format!(
                "已移除重复/冲突项，其他识别结果保持不变；剩余 {} 个 PDF 文件。",
                self.selected_files.len()
            );
        } else if let Some(report) = &self.preview {
            self.status = format!(
                "列表已更新：可处理 {} 个，跳过 {} 个。",
                report.successful, report.skipped
            );
        } else if self.preview.is_none() {
            self.start_preview(window, cx);
        }
    }

    fn choose_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择发票 PDF 文件".into()),
        });
        let view = cx.entity();
        cx.spawn_in(window, async move |_, window| {
            let paths = match receiver.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => return,
                Ok(Err(error)) => {
                    let _ = window.update(|_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.push_toast(ToastKind::Error, format!("无法选择文件：{error}"), cx);
                        });
                    });
                    return;
                }
                Err(error) => {
                    let _ = window.update(|_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.push_toast(
                                ToastKind::Error,
                                format!("文件选择窗口关闭异常：{error}"),
                                cx,
                            );
                        });
                    });
                    return;
                }
            };

            let mut pdfs: Vec<PathBuf> = paths
                .into_iter()
                .filter(|path| {
                    path.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
                })
                .collect();
            pdfs.sort();
            pdfs.dedup();
            let _ = window.update(|window, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.selected_files = pdfs;
                    this.preview = None;
                    this.copied = false;
                    if this.selected_files.is_empty() {
                        this.status = "所选项目中没有 PDF 文件。".to_string();
                        this.push_toast(ToastKind::Info, "所选项目中没有 PDF 文件", cx);
                    } else {
                        this.status = format!(
                            "已选择 {} 个 PDF 文件，正在自动识别预览…",
                            this.selected_files.len()
                        );
                        this.start_preview(window, cx);
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn choose_output_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择重命名后 PDF 的输出文件夹".into()),
        });
        let view = cx.entity();
        cx.spawn_in(window, async move |_, window| {
            let selected = match receiver.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => {
                    let _ = window.update(|_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.push_toast(
                                ToastKind::Error,
                                format!("无法选择输出目录：{error}"),
                                cx,
                            );
                        });
                    });
                    return;
                }
                Err(error) => {
                    let _ = window.update(|_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.push_toast(
                                ToastKind::Error,
                                format!("目录选择窗口关闭异常：{error}"),
                                cx,
                            );
                        });
                    });
                    return;
                }
            };
            if let Some(path) = selected {
                let _ = window.update(|window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.output_dir = path;
                        this.copied = false;
                        this.save_preferences(cx);
                        if this.selected_files.is_empty() {
                            this.status = "输出目录已更新。".to_string();
                            this.push_toast(ToastKind::Info, "输出目录已更新", cx);
                        } else {
                            this.start_preview(window, cx);
                        }
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    fn start_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.selected_files.is_empty() {
            return;
        }
        let files = self.selected_files.clone();
        let output_dir = self.output_dir.clone();
        let force_ocr = self.force_ocr;
        let rule = self.rule.clone();
        let view = cx.entity();
        self.clear_duplicate_toast(cx);
        self.busy = true;
        self.copied = false;
        self.preview = None;
        self.status = format!("正在识别 {} 个文件并生成预览…", files.len());
        let (generation, progress_tx) = self.start_progress_updates(window, cx, None);
        cx.notify();

        let task = cx.background_spawn(async move {
            process_pdf_paths_with_updates(&files, &output_dir, true, force_ocr, &rule, |update| {
                let _ = progress_tx.try_send((generation, update));
            })
            .map_err(|error| error.to_string())
        });
        cx.spawn_in(window, async move |_, window| {
            let result = task.await;
            let _ = window.update(|_, cx| {
                let _ = view.update(cx, |this, cx| {
                    if this.preview_generation != generation {
                        return;
                    }
                    this.busy = false;
                    match result {
                        Ok(mut report) => {
                            report.recompute_targets(&this.rule, &this.output_dir);
                            this.status = format!(
                                "预览完成：可处理 {} 个，跳过 {} 个，发现 {} 组重复。",
                                report.successful,
                                report.skipped,
                                report.duplicates.len()
                            );
                            this.preview = Some(report);
                            this.refresh_duplicate_toast(cx);
                        }
                        Err(error) => {
                            this.status = "预览失败，请查看右下角错误提示。".to_string();
                            this.push_toast(ToastKind::Error, error, cx);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn start_duplicate_refresh(
        &mut self,
        sources: HashSet<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let files = self
            .selected_files
            .iter()
            .filter(|path| sources.contains(*path))
            .cloned()
            .collect::<Vec<_>>();
        if files.is_empty() {
            return;
        }

        let output_dir = self.output_dir.clone();
        let force_ocr = self.force_ocr;
        let rule = self.rule.clone();
        let view = cx.entity();
        self.busy = true;
        self.copied = false;
        self.status = format!("正在重新识别 {} 个重复项；其他文件保持不变。", files.len());
        let (generation, progress_tx) =
            self.start_progress_updates(window, cx, Some(sources.clone()));
        cx.notify();

        let task = cx.background_spawn(async move {
            process_pdf_paths_with_updates(&files, &output_dir, true, force_ocr, &rule, |update| {
                let _ = progress_tx.try_send((generation, update));
            })
            .map_err(|error| error.to_string())
        });
        cx.spawn_in(window, async move |_, window| {
            let result = task.await;
            let _ = window.update(|_, cx| {
                let _ = view.update(cx, |this, cx| {
                    if this.preview_generation != generation {
                        return;
                    }
                    this.busy = false;
                    let mut refresh_error = None;
                    if let Some(report) = &mut this.preview {
                        match result {
                            Ok(mut updated) => {
                                report.items.retain(|item| !sources.contains(&item.source));
                                report.items.append(&mut updated.items);
                                report.duplicates.retain(|pair| {
                                    pair.kind == crate::processor::DuplicateKind::ExistingTargets
                                        || (!sources.contains(&pair.first)
                                            && !sources.contains(&pair.second))
                                });
                                report
                                    .duplicates
                                    .extend(updated.duplicates.into_iter().filter(|pair| {
                                        pair.kind
                                            != crate::processor::DuplicateKind::ExistingTargets
                                    }));
                                report.recompute_targets_for(
                                    &this.rule,
                                    &this.output_dir,
                                    Some(&sources),
                                );
                                this.status = format!(
                                    "重复项已更新，其他文件保持不变：可处理 {} 个，跳过 {} 个。",
                                    report.successful, report.skipped
                                );
                            }
                            Err(error) => {
                                report.items.retain(|item| !sources.contains(&item.source));
                                report.items.extend(sources.iter().cloned().map(|source| {
                                    crate::processor::BatchItemResult {
                                        source,
                                        target: None,
                                        fields: None,
                                        source_type: "hash",
                                        status: BatchItemStatus::ProcessingFailure(error.clone()),
                                    }
                                }));
                                report.duplicates.retain(|pair| {
                                    pair.kind == crate::processor::DuplicateKind::ExistingTargets
                                        || (!sources.contains(&pair.first)
                                            && !sources.contains(&pair.second))
                                });
                                report.recompute_targets_for(
                                    &this.rule,
                                    &this.output_dir,
                                    Some(&sources),
                                );
                                this.status =
                                    "重复项更新失败；其他文件的识别结果未更改。".to_string();
                                refresh_error = Some(error);
                            }
                        }
                        report.items.sort_by_key(|item| {
                            this.selected_files
                                .iter()
                                .position(|source| source == &item.source)
                                .unwrap_or(usize::MAX)
                        });
                    }
                    if let Some(error) = refresh_error {
                        this.push_toast(ToastKind::Error, error, cx);
                    }
                    this.refresh_duplicate_toast(cx);
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn start_copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.preview.as_ref() else {
            return;
        };
        if self.busy || report.successful == 0 {
            return;
        }

        let report = report.clone();
        let output_dir = self.output_dir.clone();
        let view = cx.entity();
        self.busy = true;
        self.status = "正在复制并重命名文件…".to_string();
        cx.notify();

        let task = cx.background_spawn(async move {
            copy_preview_results(&report, &output_dir).map_err(|error| error.to_string())
        });
        cx.spawn_in(window, async move |_, window| {
            let result = task.await;
            let _ = window.update(|_, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.busy = false;
                    match result {
                        Ok(copied) => {
                            this.copied = true;
                            this.status =
                                format!("已复制并重命名 {copied} 个文件；源文件未移动或删除。");
                            this.push_toast(
                                ToastKind::Success,
                                format!("已完成：复制 {copied} 个文件"),
                                cx,
                            );
                        }
                        Err(error) => {
                            this.status = "复制失败，请查看右下角错误提示。".to_string();
                            this.push_toast(ToastKind::Error, error, cx);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }
}

impl Render for InvoiceRenameApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = if self.dark_mode {
            Palette::dark()
        } else {
            Palette::light()
        };
        let is_busy = self.busy;
        let can_copy = !is_busy
            && !self.copied
            && self
                .preview
                .as_ref()
                .is_some_and(|report| report.successful > 0);

        // 1. 顶部标题与全部操作按钮
        let header = h_flex()
            .justify_between()
            .gap_3()
            .px_5()
            .py_3()
            .bg(p.bg_surface)
            .border_b_1()
            .border_color(p.border)
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_base()
                            .text_color(p.text_primary)
                            .child("发票批量重命名"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child("本地离线 OCR · 仅复制不改动源文件"),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("choose-files")
                            .px_3()
                            .py(px(6.))
                            .rounded(px(8.))
                            .bg(p.bg_elevated)
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.text_primary)
                            .disabled(is_busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_files(window, cx);
                            }))
                            .child("选择 PDF"),
                    )
                    .child(
                        Button::new("copy-and-rename")
                            .px(px(14.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .bg(p.success)
                            .text_xs()
                            .text_color(rgb(0xffffff))
                            .disabled(!can_copy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_copy(window, cx);
                            }))
                            .child("确认复制并重命名"),
                    )
                    .child(
                        Button::new("toggle-theme")
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.text_secondary)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dark_mode = !this.dark_mode;
                                this.save_preferences(cx);
                                cx.notify();
                            }))
                            .child(if self.dark_mode { "浅色" } else { "深色" }),
                    ),
            );

        // 2. 命名规则自定义栏（无预设：可排序字段芯片 + 自由输入日期格式/分隔符 + 金额开关 + 示例）
        let mut token_row = h_flex().gap(px(6.));
        let token_len = self.rule.tokens.len();
        for (idx, tok) in self.rule.tokens.iter().copied().enumerate() {
            let (bg, fg) = if !tok.enabled {
                (p.bg_input, p.text_muted)
            } else {
                match tok.kind {
                    FieldKind::Date => (p.chip_date_bg, p.chip_date_fg),
                    FieldKind::IssuerCompany | FieldKind::RecipientCompany => {
                        (p.chip_company_bg, p.chip_company_fg)
                    }
                    FieldKind::Price => (p.chip_price_bg, p.chip_price_fg),
                }
            };
            let chip = h_flex()
                .gap(px(4.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(8.))
                .bg(bg)
                .border_1()
                .border_color(if tok.enabled {
                    p.border
                } else {
                    p.border_subtle
                })
                .child(
                    Button::new(("tok-left", idx))
                        .px(px(3.))
                        .text_xs()
                        .text_color(fg)
                        .disabled(idx == 0)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.rule.move_token(idx, idx - 1);
                            this.on_rule_changed(cx);
                        }))
                        .child("‹"),
                )
                .child(
                    Button::new(("tok-toggle", idx))
                        .px(px(2.))
                        .text_xs()
                        .text_color(fg)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.rule.toggle_token(idx) {
                                this.on_rule_changed(cx);
                            } else {
                                this.push_toast(ToastKind::Info, "至少需要保留一个命名字段", cx);
                            }
                        }))
                        .child(tok.kind.label()),
                )
                .child(
                    Button::new(("tok-right", idx))
                        .px(px(3.))
                        .text_xs()
                        .text_color(fg)
                        .disabled(idx + 1 >= token_len)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.rule.move_token(idx, idx + 1);
                            this.on_rule_changed(cx);
                        }))
                        .child("›"),
                );
            token_row = token_row.child(chip);
        }

        let rule_bar = v_flex()
            .gap(px(10.))
            .px_5()
            .py_3()
            .bg(p.bg_app)
            .border_b_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().text_xs().text_color(p.text_muted).child("命名顺序"))
                            .child(token_row)
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child("点 ‹ › 排序，点名称启停"),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .px(px(8.))
                                    .py(px(4.))
                                    .rounded(px(8.))
                                    .bg(p.bg_input)
                                    .border_1()
                                    .border_color(p.border)
                                    .child(
                                        div()
                                            .max_w(px(220.))
                                            .truncate()
                                            .text_xs()
                                            .text_color(p.text_secondary)
                                            .child(self.output_dir.display().to_string()),
                                    )
                                    .child(
                                        Button::new("choose-output")
                                            .px(px(6.))
                                            .py(px(2.))
                                            .rounded(px(4.))
                                            .text_xs()
                                            .text_color(p.primary)
                                            .disabled(is_busy)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.choose_output_dir(window, cx);
                                            }))
                                            .child("更改"),
                                    ),
                            )
                            .child(
                                Button::new("toggle-force-ocr")
                                    .px(px(10.))
                                    .py(px(4.))
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(if self.force_ocr { p.primary } else { p.border })
                                    .bg(if self.force_ocr {
                                        p.badge_text_bg
                                    } else {
                                        p.bg_input
                                    })
                                    .text_xs()
                                    .text_color(if self.force_ocr {
                                        p.badge_text_fg
                                    } else {
                                        p.text_secondary
                                    })
                                    .disabled(is_busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.force_ocr = !this.force_ocr;
                                        this.save_preferences(cx);
                                        this.copied = false;
                                        this.preview = None;
                                        this.start_preview(window, cx);
                                        cx.notify();
                                    }))
                                    .child(if self.force_ocr {
                                        "强制 OCR：开"
                                    } else {
                                        "强制 OCR：关"
                                    }),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div().text_xs().text_color(p.text_muted).child("日期格式"),
                                    )
                                    .child(
                                        div()
                                            .w(px(140.))
                                            .px_2()
                                            .py(px(4.))
                                            .rounded(px(6.))
                                            .bg(p.bg_input)
                                            .border_1()
                                            .border_color(p.border)
                                            .text_xs()
                                            .text_color(p.text_primary)
                                            .child(Input::new(&self.date_fmt_input)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child("YYYY/YY/MM/DD"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_xs().text_color(p.text_muted).child("分隔符"))
                                    .child(
                                        div()
                                            .w(px(64.))
                                            .px_2()
                                            .py(px(4.))
                                            .rounded(px(6.))
                                            .bg(p.bg_input)
                                            .border_1()
                                            .border_color(p.border)
                                            .text_xs()
                                            .text_color(p.text_primary)
                                            .child(Input::new(&self.sep_input)),
                                    ),
                            )
                            .child(
                                Button::new("toggle-trim-price")
                                    .px_2()
                                    .py(px(4.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(if self.rule.trim_price {
                                        p.primary
                                    } else {
                                        p.border
                                    })
                                    .bg(if self.rule.trim_price {
                                        p.badge_text_bg
                                    } else {
                                        p.bg_input
                                    })
                                    .text_xs()
                                    .text_color(if self.rule.trim_price {
                                        p.badge_text_fg
                                    } else {
                                        p.text_secondary
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.rule.trim_price = !this.rule.trim_price;
                                        this.on_rule_changed(cx);
                                    }))
                                    .child(if self.rule.trim_price {
                                        "去除 .00：开"
                                    } else {
                                        "去除 .00：关"
                                    }),
                            ),
                    )
                    .child(badge(
                        format!("示例  {}", self.rule.example_filename()),
                        p.badge_text_bg,
                        p.badge_text_fg,
                    )),
            );

        // 3. 筛选与统计栏
        let (ok_count, skip_count, total_amount) = match &self.preview {
            Some(r) => (r.successful, r.skipped, r.total_amount()),
            None => (0, 0, 0.0),
        };
        let make_filter = |id: &'static str, label: &'static str, target: DiffFilter| {
            let active = self.filter == target;
            Button::new(id)
                .px(px(10.))
                .py(px(4.))
                .rounded(px(6.))
                .bg(if active { p.bg_elevated } else { p.bg_app })
                .text_xs()
                .text_color(if active { p.text_primary } else { p.text_muted })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.filter = target;
                    cx.notify();
                }))
                .child(label)
        };

        let toolbar = h_flex()
            .justify_between()
            .px_5()
            .py_2()
            .bg(p.bg_app)
            .border_b_1()
            .border_color(p.border_subtle)
            .child(
                h_flex()
                    .gap_2()
                    .child(make_filter("filter-all", "全部", DiffFilter::All))
                    .child(make_filter("filter-ok", "可处理", DiffFilter::Ok))
                    .child(make_filter(
                        "filter-issue",
                        "跳过 / 失败",
                        DiffFilter::Issue,
                    ))
                    .child(
                        Button::new("clear-files")
                            .px_2()
                            .py(px(4.))
                            .rounded(px(6.))
                            .text_xs()
                            .text_color(p.text_muted)
                            .disabled(is_busy || self.selected_files.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected_files.clear();
                                this.preview = None;
                                this.copied = false;
                                this.clear_duplicate_toast(cx);
                                this.status = "列表已清空，请重新选择 PDF 文件。".to_string();
                                cx.notify();
                            }))
                            .child("清空列表"),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .text_xs()
                    .child(
                        div()
                            .text_color(p.text_secondary)
                            .child(format!("共 {}", self.selected_files.len())),
                    )
                    .child(
                        div()
                            .text_color(p.success)
                            .child(format!("可处理 {ok_count}")),
                    )
                    .child(
                        div()
                            .text_color(p.warning)
                            .child(format!("跳过 {skip_count}")),
                    )
                    .child(
                        div()
                            .text_color(p.text_secondary)
                            .child(format!("合计 ¥{total_amount:.2}")),
                    ),
            );

        // 4. 对称左右表头 + 逐行对齐对照列表
        let diff_header = h_flex()
            .px_5()
            .py(px(8.))
            .bg(p.bg_list)
            .border_b_1()
            .border_color(p.border_subtle)
            .text_xs()
            .text_color(p.text_muted)
            .child(div().w_1_2().child("原文件名"))
            .child(div().w(px(32.)).text_center().child(""))
            .child(div().flex_1().child("修改后名称（实时随规则更新）"));

        let mut rows = v_flex().flex_1().w_full();
        if self.selected_files.is_empty() {
            rows = rows.child(
                v_flex()
                    .py(px(80.))
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.text_secondary)
                            .child("列表为空"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child("点击顶部「选择 PDF」导入发票文件"),
                    ),
            );
        } else if let Some(report) = &self.preview {
            let mut shown = 0usize;
            for (idx, item) in report.items.iter().enumerate() {
                let is_ok = matches!(item.status, BatchItemStatus::Completed);
                if self.filter == DiffFilter::Ok && !is_ok {
                    continue;
                }
                if self.filter == DiffFilter::Issue && is_ok {
                    continue;
                }
                shown += 1;

                let src_path = item.source.clone();
                let input_name = item
                    .source
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let size_text = std::fs::metadata(&item.source)
                    .map(|m| format_file_size(m.len()))
                    .unwrap_or_default();

                let mode_badge = match item.source_type {
                    "ocr" => badge("OCR", p.badge_ocr_bg, p.badge_ocr_fg),
                    "hash" => badge("HASH", p.badge_warn_bg, p.badge_warn_fg),
                    _ => badge("TEXT", p.badge_text_bg, p.badge_text_fg),
                };

                let mut right = h_flex().flex_1().min_w_0().justify_between().gap_2();
                match &item.status {
                    BatchItemStatus::Completed => {
                        let target_name = item
                            .target
                            .as_deref()
                            .and_then(Path::file_name)
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        let mut left_of_right = h_flex().flex_1().min_w_0().gap_2().child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(p.text_primary)
                                .child(target_name),
                        );
                        if self.copied {
                            left_of_right =
                                left_of_right.child(badge("已复制", p.badge_ok_bg, p.badge_ok_fg));
                        }
                        right = right.child(left_of_right).child(mode_badge);
                    }
                    BatchItemStatus::Duplicate(first) => {
                        let first_name = first
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        right = right
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(format!("与 {first_name} 内容相同，已跳过")),
                            )
                            .child(badge("重复", p.danger_bg, p.toast_error_text));
                    }
                    BatchItemStatus::TargetNameConflict(first) => {
                        let first_name = first
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        let target_name = item
                            .target
                            .as_ref()
                            .and_then(|target| target.file_name())
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        right = right
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(format!(
                                        "目标名冲突：{target_name} 与 {first_name}，已跳过"
                                    )),
                            )
                            .child(badge("冲突", p.danger_bg, p.toast_error_text));
                    }
                    BatchItemStatus::MissingFields => {
                        right = right
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_xs()
                                    .text_color(p.warning)
                                    .child("未能提取完整字段"),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(badge("跳过", p.badge_warn_bg, p.badge_warn_fg))
                                    .child(mode_badge),
                            );
                    }
                    BatchItemStatus::RenderFailure(error) => {
                        right = right
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(format!("渲染失败：{error}")),
                            )
                            .child(badge("失败", p.danger_bg, p.toast_error_text));
                    }
                    BatchItemStatus::ProcessingFailure(error) => {
                        right = right
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_xs()
                                    .text_color(p.danger)
                                    .child(format!("处理失败：{error}")),
                            )
                            .child(badge("失败", p.danger_bg, p.toast_error_text));
                    }
                }

                rows = rows.child(
                    h_flex()
                        .px_5()
                        .py(px(10.))
                        .border_b_1()
                        .border_color(p.border_subtle)
                        .bg(p.bg_list)
                        .child(
                            h_flex()
                                .w_1_2()
                                .min_w_0()
                                .gap_2()
                                .child(
                                    Button::new(("rm-preview", idx))
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .text_xs()
                                        .text_color(p.text_muted)
                                        .disabled(is_busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.remove_file(&src_path, window, cx);
                                        }))
                                        .child("×"),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(1.))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .text_color(p.text_secondary)
                                                .child(input_name),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.text_muted)
                                                .child(size_text),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .w(px(32.))
                                .text_center()
                                .text_xs()
                                .text_color(if is_ok { p.success } else { p.text_muted })
                                .child("→"),
                        )
                        .child(right),
                );
            }
            if shown == 0 {
                rows = rows.child(
                    div()
                        .py(px(64.))
                        .text_center()
                        .text_xs()
                        .text_color(p.text_muted)
                        .child("当前筛选下没有记录。"),
                );
            }
        } else {
            for (idx, path) in self.selected_files.iter().enumerate() {
                let src_path = path.clone();
                let input_name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();
                let size_text = std::fs::metadata(path)
                    .map(|m| format_file_size(m.len()))
                    .unwrap_or_default();

                rows = rows.child(
                    h_flex()
                        .px_5()
                        .py(px(10.))
                        .border_b_1()
                        .border_color(p.border_subtle)
                        .bg(p.bg_list)
                        .child(
                            h_flex()
                                .w_1_2()
                                .min_w_0()
                                .gap_2()
                                .child(
                                    Button::new(("rm-pending", idx))
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .text_xs()
                                        .text_color(p.text_muted)
                                        .disabled(is_busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.remove_file(&src_path, window, cx);
                                        }))
                                        .child("×"),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(1.))
                                        .child(
                                            div()
                                                .truncate()
                                                .text_xs()
                                                .text_color(p.text_secondary)
                                                .child(input_name),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.text_muted)
                                                .child(size_text),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .w(px(32.))
                                .text_center()
                                .text_xs()
                                .text_color(p.text_muted)
                                .child("→"),
                        )
                        .child(
                            h_flex()
                                .flex_1()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text_muted)
                                        .child("选择 PDF 后会自动识别并生成新名称"),
                                )
                                .child(badge("待识别", p.bg_elevated, p.text_muted)),
                        ),
                );
            }
        }

        // 5. 极简底部状态栏
        let status_dot_color = if is_busy {
            p.primary
        } else if self.copied {
            p.success
        } else if self.preview.is_some() {
            p.primary
        } else {
            p.text_muted
        };

        let footer = h_flex()
            .justify_between()
            .px_5()
            .py(px(8.))
            .bg(p.bg_surface)
            .border_t_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().size(px(8.)).rounded_full().bg(status_dot_color))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text_secondary)
                            .child(self.status.clone()),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.text_muted)
                    .child("所有操作按钮均位于顶部"),
            );

        // 6. 右下角 Toast 堆栈（报错 Toast 不会自动关闭）
        let mut toast_layer = v_flex().absolute().bottom(px(44.)).right(px(20.)).gap_2();
        for toast in &self.toasts {
            let toast_id = toast.id;
            toast_layer = toast_layer.child(toast_card(
                toast,
                p,
                cx.listener(move |this, _, _, cx| {
                    this.dismiss_toast(toast_id, cx);
                }),
            ));
        }

        let rendered = div()
            .relative()
            .size_full()
            .bg(p.bg_app)
            .text_color(p.text_primary)
            .child(
                v_flex()
                    .size_full()
                    .child(header)
                    .child(rule_bar)
                    .child(toolbar)
                    .child(diff_header)
                    .child(
                        div()
                            .id("diff-scroll")
                            .flex_1()
                            .w_full()
                            .overflow_y_scroll()
                            .child(rows),
                    )
                    .child(footer),
            )
            .when(!self.toasts.is_empty(), |el| el.child(toast_layer));
        if let Some(probe) = &self.startup_probe {
            probe.mark_first_render();
        }
        rendered
    }
}

pub(crate) fn run(startup_probe: Option<StartupProbe>) {
    if let Some(probe) = &startup_probe {
        probe.mark("gui_run_enter");
    }
    let application = application();
    if let Some(probe) = &startup_probe {
        probe.mark("platform_initialized");
    }
    application.run(move |cx: &mut App| {
        if let Some(probe) = &startup_probe {
            probe.mark("gpui_run_callback");
        }
        gpui_base::init(cx);
        if let Some(probe) = &startup_probe {
            probe.mark("gpui_base_initialized");
        }
        let options = WindowOptions {
            titlebar: Some(gpui::TitlebarOptions {
                title: Some("Invoice Rename OCR".into()),
                ..Default::default()
            }),
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::centered(
                None,
                gpui::size(px(1080.), px(720.)),
                cx,
            ))),
            ..Default::default()
        };
        let window_probe = startup_probe.clone();
        cx.open_window(options, move |window, cx| {
            let app = cx.new(|cx| InvoiceRenameApp::new(window, cx, window_probe));
            cx.new(|cx| Root::new(app, window, cx))
        })
        .detach_and_log_err(cx);
        if let Some(probe) = &startup_probe {
            probe.mark("window_open_requested");
        }
        cx.activate(true);
        if let Some(probe) = &startup_probe {
            probe.mark("application_activated");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_preferences_round_trip_all_persisted_settings() {
        let mut preferences = GuiPreferences::default();
        preferences.output_dir = Some(PathBuf::from("output"));
        preferences.force_ocr = true;
        preferences.dark_mode = false;
        preferences.rule.move_token(0, 2);
        preferences.rule.tokens[1].enabled = false;
        preferences.rule.date_fmt = "YYYY.MM.DD".to_string();
        preferences.rule.sep = "_".to_string();
        preferences.rule.trim_price = true;

        let encoded = serde_json::to_string(&preferences).unwrap();
        let restored: GuiPreferences = serde_json::from_str(&encoded).unwrap();

        assert_eq!(restored.output_dir, preferences.output_dir);
        assert_eq!(restored.force_ocr, preferences.force_ocr);
        assert_eq!(restored.dark_mode, preferences.dark_mode);
        assert_eq!(restored.rule.tokens, preferences.rule.tokens);
        assert_eq!(restored.rule.date_fmt, preferences.rule.date_fmt);
        assert_eq!(restored.rule.sep, preferences.rule.sep);
        assert_eq!(restored.rule.trim_price, preferences.rule.trim_price);
    }
}
