use crate::{BatchItemStatus, BatchReport, copy_preview_results, process_pdf_paths};
use gpui::{
    App, AppContext, Context, PathPromptOptions, Render, Window, WindowOptions, prelude::*, px, rgb,
};
use gpui_base::{Button, Root, h_flex, v_flex};
use gpui_platform::application;
use std::path::{Path, PathBuf};

struct InvoiceRenameApp {
    selected_files: Vec<PathBuf>,
    output_dir: PathBuf,
    force_ocr: bool,
    busy: bool,
    status: String,
    error: Option<String>,
    preview: Option<BatchReport>,
}

impl InvoiceRenameApp {
    fn new() -> Self {
        let working_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            selected_files: Vec::new(),
            output_dir: working_dir.join("dist"),
            force_ocr: false,
            busy: false,
            status: "请选择要处理的 PDF 文件。".to_string(),
            error: None,
            preview: None,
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
                            this.error = Some(format!("无法选择文件：{error}"));
                            cx.notify();
                        });
                    });
                    return;
                }
                Err(error) => {
                    let _ = window.update(|_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.error = Some(format!("文件选择窗口关闭异常：{error}"));
                            cx.notify();
                        });
                    });
                    return;
                }
            };

            let mut pdfs: Vec<PathBuf> = paths
                .into_iter()
                .filter(|path| {
                    path.extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
                })
                .collect();
            pdfs.sort();
            pdfs.dedup();
            let _ = window.update(|_, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.selected_files = pdfs;
                    this.preview = None;
                    this.error = None;
                    this.status = if this.selected_files.is_empty() {
                        "所选项目中没有 PDF 文件。".to_string()
                    } else {
                        format!("已选择 {} 个 PDF 文件。", this.selected_files.len())
                    };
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
                            this.error = Some(format!("无法选择输出目录：{error}"));
                            cx.notify();
                        });
                    });
                    return;
                }
                Err(error) => {
                    let _ = window.update(|_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.error = Some(format!("目录选择窗口关闭异常：{error}"));
                            cx.notify();
                        });
                    });
                    return;
                }
            };
            if let Some(path) = selected {
                let _ = window.update(|_, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.output_dir = path;
                        this.preview = None;
                        this.error = None;
                        this.status = "输出目录已更新，请重新预览。".to_string();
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
        let view = cx.entity();
        self.busy = true;
        self.preview = None;
        self.error = None;
        self.status = format!("正在识别 {} 个文件并生成预览……", files.len());
        cx.notify();

        let task = cx.background_spawn(async move {
            process_pdf_paths(&files, &output_dir, true, force_ocr, |_, _, _| {})
                .map_err(|error| error.to_string())
        });
        cx.spawn_in(window, async move |_, window| {
            let result = task.await;
            let _ = window.update(|_, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.busy = false;
                    match result {
                        Ok(report) => {
                            this.status = format!(
                                "预览完成：可处理 {} 个，跳过 {} 个。确认后才会复制文件。",
                                report.successful, report.skipped
                            );
                            this.preview = Some(report);
                        }
                        Err(error) => {
                            this.status = "预览失败。".to_string();
                            this.error = Some(error);
                        }
                    }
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
        self.error = None;
        self.status = "正在复制并重命名文件……".to_string();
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
                            this.status =
                                format!("已复制并重命名 {copied} 个文件；源文件未移动或删除。");
                        }
                        Err(error) => {
                            this.status = "复制失败，请检查输出目录后重新预览。".to_string();
                            this.error = Some(error);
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
        let is_busy = self.busy;
        let can_preview = !is_busy && !self.selected_files.is_empty();
        let can_copy = !is_busy
            && self
                .preview
                .as_ref()
                .is_some_and(|report| report.successful > 0);

        let mut selected_files = v_flex().gap_1();
        for path in &self.selected_files {
            selected_files = selected_files.child(
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
            );
        }

        let mut preview_rows = v_flex().gap_1();
        if let Some(report) = &self.preview {
            for item in &report.items {
                let input_name = item
                    .source
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let row = match &item.status {
                    BatchItemStatus::Completed => {
                        let target_name = item
                            .target
                            .as_deref()
                            .and_then(Path::file_name)
                            .unwrap_or_default()
                            .to_string_lossy();
                        format!("{input_name}  ->  {target_name}")
                    }
                    BatchItemStatus::MissingFields => {
                        format!("{input_name}  ->  跳过：未能提取完整字段")
                    }
                    BatchItemStatus::RenderFailure(error) => {
                        format!("{input_name}  ->  渲染失败：{error}")
                    }
                };
                preview_rows = preview_rows.child(row);
            }
        }

        let mut root = v_flex()
            .size_full()
            .gap_3()
            .p_4()
            .child("发票批量重命名")
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("choose-files")
                            .px_3()
                            .py_2()
                            .rounded(px(6.))
                            .bg(rgb(0x2563eb))
                            .text_color(rgb(0xffffff))
                            .disabled(is_busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_files(window, cx);
                            }))
                            .child("选择 PDF 文件"),
                    )
                    .child(
                        Button::new("choose-output")
                            .px_3()
                            .py_2()
                            .rounded(px(6.))
                            .border_1()
                            .disabled(is_busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_output_dir(window, cx);
                            }))
                            .child("选择输出目录"),
                    )
                    .child(
                        Button::new("toggle-force-ocr")
                            .px_3()
                            .py_2()
                            .rounded(px(6.))
                            .border_1()
                            .disabled(is_busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.force_ocr = !this.force_ocr;
                                cx.notify();
                            }))
                            .child(if self.force_ocr {
                                "强制 OCR：开启"
                            } else {
                                "强制 OCR：关闭"
                            }),
                    ),
            )
            .child(format!("输出目录：{}", self.output_dir.display()))
            .child(format!("已选择 {} 个 PDF 文件", self.selected_files.len()))
            .child(selected_files)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("preview")
                            .px_3()
                            .py_2()
                            .rounded(px(6.))
                            .bg(rgb(0x2563eb))
                            .text_color(rgb(0xffffff))
                            .disabled(!can_preview)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_preview(window, cx);
                            }))
                            .child("识别并预览"),
                    )
                    .child(
                        Button::new("copy-and-rename")
                            .px_3()
                            .py_2()
                            .rounded(px(6.))
                            .bg(rgb(0x15803d))
                            .text_color(rgb(0xffffff))
                            .disabled(!can_copy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_copy(window, cx);
                            }))
                            .child("确认复制并重命名"),
                    ),
            )
            .child(self.status.clone());

        if let Some(error) = &self.error {
            root = root.child(error.clone());
        }
        if self.preview.is_some() {
            root = root.child(preview_rows);
        }
        root
    }
}

pub(crate) fn run() {
    application().run(|cx: &mut App| {
        gpui_base::init(cx);
        cx.open_window(WindowOptions::default(), |window, cx| {
            let app = cx.new(|_| InvoiceRenameApp::new());
            cx.new(|cx| Root::new(app, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
