# invoice-rename-ocr

将 `from` 目录中的发票 PDF 识别并重命名到 `dist` 目录：

```powershell
cargo run
```

默认启动命令行批处理。添加 `--gui` 可打开图形界面，选择多份 PDF、设定输出目录、预览识别结果后再确认复制并重命名；原始 PDF 会保留。也可以通过命令行显式指定输入和输出目录，或使用 `--dry-run` 预览结果。

PP-OCRv6 Small 的检测模型、识别模型和字典已嵌入程序；运行 OCR 不需要下载模型。PDF 渲染仍需要与目标平台和架构匹配的 PDFium 动态库。Windows 发布时请将 `pdfium.dll` 放在 exe 同目录；程序也会尝试从当前工作目录或系统库路径加载。

## Windows 安装与升级

Windows x64 MSI 安装包通过推送 `vMAJOR.MINOR.PATCH` 格式的 Git tag 自动构建并发布。MSI 是每用户安装，程序安装在 `%LOCALAPPDATA%\Programs\Invoice Rename OCR`；开始菜单快捷方式会打开 GUI，默认从“文档\InvoiceRenameOCR\from”读取 PDF，并将结果写入 `dist`。升级 MSI 会替换程序文件，保留输入和输出目录中的用户文件。

安装较新版本时，MSI 会升级并替换旧版程序文件；“文档\InvoiceRenameOCR”中的 `from` 和 `dist` 数据会保留。构建本地安装包需要安装 WiX Toolset 5.0.2（`dotnet tool install --global wix --version 5.0.2`），然后运行：

```powershell
.\scripts\build-msi.ps1
```

安装包输出到 `target\msi`。
