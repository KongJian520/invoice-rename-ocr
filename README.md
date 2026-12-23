# invoice-rename-ocr

将 `from` 目录中的发票 PDF 识别并重命名到 `dist` 目录：

```powershell
cargo run
```

默认启动命令行批处理。添加 `--gui` 可打开图形界面，选择多份 PDF 后会自动识别并生成预览；检查结果后确认复制并重命名，原始 PDF 会保留。也可以通过命令行显式指定输入和输出目录，或使用 `--dry-run` 预览结果。

图形界面会显示逐文件识别进度。程序会先对全部源文件和目标目录执行哈希去重，再使用最多两个独立 OCR 工作线程并行识别唯一文件；单个文件识别完成后会立即更新预览。若删除重复组中的任一文件，只重新识别该组剩余文件，其他预览结果和目标名称保持不变。

图形界面的输出目录、强制 OCR、主题和命名规则会自动保存到用户配置目录（Windows：`%APPDATA%\Invoice Rename OCR\preferences.json`），下次启动时恢复；已选文件列表不会保存。

程序会在识别前使用 BLAKE3 内容哈希检测源文件和目标目录中的重复文件。源目录重复项及已存在于目标目录的文件会跳过，并报告两份文件名；目标目录中已有的重复文件也会一并报告。复制前会重新检查内容，避免预览后产生重复副本。

如果多个文件生成相同的目标文件名，程序会报告内容重复或目标名冲突，不会静默追加 `_1`。内容不同的同名冲突会跳过冲突项，不覆盖已有文件。

命名规则可以分别选择开票公司（销售方）和收票公司（购买方）；默认文件名会同时包含两者，识别到的公司名按发票中的购买方、销售方顺序提取。

PP-OCRv6 Small 的检测模型、识别模型和字典已嵌入程序；运行 OCR 不需要下载模型。PDF 渲染仍需要与目标平台和架构匹配的 PDFium 动态库。Windows 发布时请将 `pdfium.dll` 放在 exe 同目录；程序也会尝试从当前工作目录或系统库路径加载。

## Windows 安装与升级

Windows x64 MSI 安装包在推送与 `Cargo.toml` 版本一致的 `vMAJOR.MINOR.PATCH` Git tag 后，由 GitHub Actions 自动测试、构建并发布 Release。Release 正文会包含 GitHub 自动生成的变更说明，并附上同一份 `CHANGELOG.md` 和 MSI 安装包。安装向导使用 WiX 标准界面，包含嵌入的中文许可协议、安装位置选择和安装进度；桌面快捷方式和开始菜单快捷方式均会自动创建。安装过程中可以取消，Windows Installer 会按 MSI 流程回滚。安装旧版本会被拦截并显示提示；如需降级，请先卸载当前版本。安装为当前用户范围，默认位置为 `%LOCALAPPDATA%\Programs\Invoice Rename OCR`，可在向导中更改；程序默认从“文档\InvoiceRenameOCR\from”读取 PDF，并将结果写入 `dist`。升级 MSI 会替换程序文件，保留输入和输出目录中的用户文件。

安装较新版本时，MSI 会升级并替换旧版程序文件；“文档\InvoiceRenameOCR”中的 `from` 和 `dist` 数据会保留。构建本地安装包需要 .NET 8 SDK 和 WiX Toolset 7.0.1。已有 WiX 时运行 `dotnet tool update --global wix --version 7.0.1`；首次安装运行 `dotnet tool install --global wix --version 7.0.1`。然后运行：

```powershell
.\scripts\build-msi.ps1
```

构建命令会显式接受 WiX 7 的 OSMF EULA（`-acceptEula wix7`）。仅在你有权代表项目/组织接受该协议后运行；费用适用条件请查看 [WiX OSMF 条款](https://docs.firegiant.com/wix/osmf/)。

### 启动性能诊断

Windows 下可通过环境变量启用启动探针。探针记录进程入口、GPUI/原生平台初始化、偏好加载、窗口创建和首次渲染树构建时间；默认关闭，不创建日志。首次渲染树构建时间不等同于画面实际呈现时间。

```powershell
$env:INVOICE_RENAME_OCR_STARTUP_TRACE = "1"
& "$env:LOCALAPPDATA\Programs\Invoice Rename OCR\invoice-rename-ocr.exe" --gui
Get-ChildItem "$env:TEMP\invoice-rename-ocr-startup-*.log" |
  Sort-Object LastWriteTime -Descending |
  Select-Object -First 1 |
  Get-Content
```

日志按进程 ID 写入 `%TEMP%`。自定义安装目录时，请将命令中的 exe 路径替换为实际安装位置。

安装包输出到 `target\msi`。
