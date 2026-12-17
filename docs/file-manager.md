# 标准文件定位入口

首次安装和普通启动都不改默认文件管理器，不挤掉已持有 org.freedesktop.FileManager1 的应用。只有交到 Sky Harbor 的请求才受此处的复用规则约束。文件关联和会话总线激活是两项独立设置。

- 临时试用可运行 sky-harbor --file-manager --new-window。已有实例也可以再运行 sky-harbor --file-manager。已有其他服务持有该名称时不替换、不排队。
- 仅在本人明确选择后，在用户数据目录 dbus-1/services 内启用同名服务文件。安装包把参考文件放在 `/usr/share/doc/sky-harbor/examples/org.freedesktop.FileManager1.service`，默认不放进总线的自动激活目录。若用户已有自定义文件，先备份并保留权限，不直接覆盖。在 Arch 上让用户会话总线重读配置或重新登录后，核实实际接收者。不同桌面可能另有优先规则。
- 如需修改目录默认程序，先记录 xdg-mime query default inode/directory，再显式指定 io.github.DoubleO0O.SkyHarbor.desktop。卸载前先还原原默认值，撤销自己放置的激活文件并恢复旧文件。包不会删除用户目录中的任何自定义配置。
- 命令行可用 sky-harbor --select 跟一个或多个路径，或 --folders 后接目录。--new-window 显式开窗。带破折号的路径前加 --。普通定位复用任一窗口已有的同目录标签，缺失项既不新建目录也不制造空白标签。

## 定位后的键盘焦点

文件已选中时，键盘仍可能由另一个窗口接收。首次从编辑器请求“显示文件位置”时，即使在 Harbor 里勾选保留原焦点，当前测试的 Sky Mirror 版本也可能把输入交给新开的文件窗口。继续编辑前请确认焦点标记和光标所在的窗口。在合成器具备保焦联动前，建议先打开目标目录，再从编辑器发出定位请求。

## 专用 Arch 图形用户复验

在未运行其他管理器的测试席位记录默认关联、用户激活文件、NameHasOwner 和窗口树。仅在该隔离用户启用服务，首次请求前确认进程未运行。测试目录预先放入 harbor.png 和 harbor.pdf 两份合成素材。

```sh
name=org.freedesktop.FileManager1
object=/org/freedesktop/FileManager1
base="file://$HOME/Documents/HarborLab"
busctl --user call "$name" "$object" "$name" ShowItems ass 2 "$base/harbor.png" "$base/harbor.pdf" ""
busctl --user list | grep FileManager1
busctl --user call "$name" "$object" "$name" ShowFolders ass 1 "file://$HOME/Downloads" ""
busctl --user call "$name" "$object" "$name" ShowItems ass 3 "$base/harbor.png" "$base/harbor.pdf" "$base/missing" ""
busctl --user call "$name" "$object" "$name" ShowItemProperties ass 1 "$base/harbor.pdf" ""
```

重复 ShowItems 观察同一窗同一目录标签和两项选择，另给不同父目录的文件验证分组。不存在项应明确提示。仅接受本地 file URI，不接受其它主机、网络协议、超大消息或任意启动命令。空请求不会触发自动恢复。退出后核对 NameHasOwner 和原默认关联，恢复所有测试设置。
