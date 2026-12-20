# Sky Harbor · 天空之港

Sky Harbor 是面向 Arch Linux 和 Wayland 的 Rust / GTK4 文件管理器。可以独立使用，也可以在同一登录会话中探测可选的 Sky Mirror 窗口接口。

**开发中，尚未达到稳定版验收条件。** 请使用隔离测试账户和可重新生成的文件。特别是跨卷移动、替换、回收与恢复，操作前请阅读[文件安全说明](docs/file-safety.md)。

## 可以试用的功能

- 首页显示常用文件夹、本机卷、可移动设备和用户添加的位置。
- 标签页支持排序、恢复关闭的页面和会话保存。双栏可在同一窗口内并排浏览。
- 文件和目录可批量设置多枚彩色标签。支持递归文件名搜索、按标签筛选和显示原路径。
- 文件队列支持冲突处理、取消、私有暂存和内容校验。图片、PDF 首页和文本可在当前窗口只读预览。
- 可按需接收 FileManager1 定位请求。安装不会自动改变默认文件管理器。

## 构建和验证

安装 Arch 构建工具及 [PKGBUILD 模板](packaging/arch/PKGBUILD.in) 所列依赖后，在仓库根运行以下命令。

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --no-default-features
cargo test --locked
cargo build --locked --release
python3 -B -m unittest discover -s scripts/qa
```

图形、卷、掉盘和故障注入测试对环境有额外要求。请逐项检查测试前提，不要在日常系统上批量运行忽略的测试。测试图像和 PDF 由 [生成脚本](tests/make_media.py) 生成。

- [安装、升级、回退与卸载](docs/arch.md)
- [界面、键盘和设备操作](docs/usage.md)
- [文件定位与撤销关联](docs/file-manager.md)

## Sky Mirror 联动状态

Harbor 侧包含版本协商、请求、取消、会话快照和回退逻辑。[会话契约草案 1.0](docs/integration/sky-mirror-v1.md) 给出双方的消息格式、能力和验收条件。[协议样本](tests/fixtures/mirror-v1.json) 用于客户端测试。现有端到端验证仍有缺口，首次开窗可能改变键盘焦点，重登后卡序和终端尚未恢复。手动翻卡和同窗预览无法证明指定格翻卡和跨格预览可用。四项联动都需要在兼容版本的嵌套和独立会话中继续验证。

当前没有正式发行版，项目许可尚未选定。
