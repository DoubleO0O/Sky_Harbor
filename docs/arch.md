# Sky Harbor 在 Arch Linux 上的安装与恢复

该包只用于本地验证。没有公开发布或选定项目许可。仅在独立的 x86_64 Arch 测试环境和合成数据上使用。包不依赖 Sky Mirror。首次启动后请查阅[使用指南](usage.md)。安装后的说明位于 `/usr/share/doc/sky-harbor/`。

## 构建

在仓库根执行下列命令。目标目录必须尚不存在，脚本固定 Git 提交并从对象库取出文件，忽略工作区未提交内容。构建用户需有 base-devel、rust、pkgconf、git、python、desktop-file-utils 和 PKGBUILD 所列运行库。用有版本锁的依赖缓存。首次准备缓存时可在源码根运行 `cargo fetch --locked --target x86_64-unknown-linux-gnu`。makepkg 阶段所有 Cargo 操作使用 frozen，不联网。

```bash
bash packaging/arch/source.sh ../harbor-source HEAD
cd ../harbor-source
sha256sum -c SHA256SUMS
export SOURCE_DATE_EPOCH="$(cat SOURCE_DATE_EPOCH)"
export CARGO_BUILD_JOBS=3
makepkg --noconfirm
pacman -Qip ./*.pkg.tar.zst
pacman -Qlp ./*.pkg.tar.zst
sha256sum ./*.pkg.tar.zst
```

版本号中 r 后为该提交可达的提交数，g 后为 12 位 Git 摘要。请使用完整历史构建。不同开发线的提交数不能用来判断先后。0.1.1 开发包提高基础版本，使提交数较少的新开发线仍可从 0.1.0 评估包升级。安装前用 `vercmp "$new_version" "$old_version"` 确认结果大于零。下载或复制包后按本批报告核对文件名和 SHA-256。无公钥发布，哈希不能证明不可信来源的身份。不要关闭 pacman 的签名检查。

## 安装、升级与回退

在专用来宾内完成系统更新并装好依赖。下文用变量 pkg 表示已经核对的单个完整安装包路径。管理员运行 `pacman -U -- "$pkg"`，用 `pacman -Qkk sky-harbor` 检查完整性。普通用户在 Wayland 会话中从应用菜单打开 Sky Harbor，或运行 `gtk4-launch io.github.DoubleO0O.SkyHarbor`。程序没有系统级常驻服务。主菜单有「新建窗口」。同一登录内重复打开普通目录时优先复用现有标签。

升级前等文件操作全部完成，选择 Ctrl+Q 整体退出。备份用户数据目录中的 sky-harbor 子目录，保留旧包及校验值，使用同一条 pacman -U 命令安装新包。失败时保留新旧状态的副本，退出应用并以旧包回退。不用旧状态直接覆盖新产生的标签。若提示状态损坏，先保留原文件，再在另一个测试用户中检查备份。界面不会从损坏状态自动重放写入或终端命令。

## 文件定位由用户选择

安装包不声明目录默认处理器，不向 D-Bus 服务目录安装 FileManager1，也不重写 mimeapps.list。使用 `sky-harbor --select -- /absolute/path/to/file` 可以明确请求定位。已开应用时执行 `sky-harbor --file-manager` 可尝试在本次登录注册标准接口，已有其他所有者时不抢占。GUI 未启动时可用 `sky-harbor --file-manager --new-window` 保持一个窗口。

需要由 D-Bus 按需启动时，只在获准的测试账户中操作。记录 `gio mime inode/directory`、`busctl --user list` 的原状态和既有用户服务文件。示例文件在 `/usr/share/doc/sky-harbor/examples/org.freedesktop.FileManager1.service`。如原位置空闲，可将示例复制到该用户 XDG_DATA_HOME 下的 dbus-1/services 同名位置，默认 XDG_DATA_HOME 是 ~/.local/share。不得覆盖已有文件。以 `busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig` 重新读取配置，必要时退出并重新登录该测试用户。原处理器仍在运行时等待其正常退出，不强制终止。仅实际发送给 Harbor 的 file URI 支持定位。

## 卸载与保留数据

先结束队列并退出。若此前手动开启了按需激活，比较用户服务文件与包内示例，撤销自己添加且未另行修改的那一份并重新加载总线。若曾自行改变关联，恢复先前记录。管理员执行 `pacman -R sky-harbor`。检查旧目录程序能正常打开、应用菜单和图标已移除、用户状态保留。包无安装或卸载脚本，不删除个人数据或回收站。

用户的 catalog.json、session.json、workspace.json 位于 XDG_DATA_HOME/sky-harbor。状态只保存于本机。回收站另按 XDG 目录规范存放。异常留下的暂存与恢复目录处理方法见 [文件安全说明](file-safety.md)。切勿按前缀批量清理。

## 随包内容与依赖

- Harbor Rust 可执行文件、项目自制的蓝色帆船 SVG 图标、桌面入口、本文、使用指南、文件定位和文件安全说明、未启用的标准服务参考、source-commit 和 cargo-dependencies.tsv。桌面图标与嵌入式图标使用同一份 SVG。其余符号图标由系统主题提供。
- GTK4、GDK Pixbuf、GLib、Graphene、glibc、libgcc 负责运行，Adwaita、hicolor、librsvg、Noto CJK 提供显示资源。GVfs、UDisks2、util-linux 用于挂载与卷信息。glycin、Poppler、bubblewrap 和 prlimit 提供有界预览。具体包名和依赖下限以本次生成的 PKGBUILD 为准。
- cargo-dependencies.tsv 由 x86_64 Linux 平台依赖解析结果和 Cargo.lock 生成，包含编译和测试依赖。它是审计入口。对外分发前另行检查所有许可证、必要声明、字体与图标权益。构建工具、测试脚本、样本和虚拟磁盘不随包安装。
