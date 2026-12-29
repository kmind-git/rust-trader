# Linux 部署

将 Linux x86_64 发布包放到普通用户可写的目录。目标机需要 Bash、tar、gzip、flock 和常用系统命令，包内的静态二进制可直接执行。

首次使用时可参考 [功能与使用示例](FEATURES.md)，按示例发单、查询盘口和回放报价。

## 解压并启动

将下面的 `VERSION` 替换为下载文件名中的发布编号。

```bash
archive=rust-trader-VERSION-linux-x86_64-musl.tar.gz
tar -xzf "$archive"
cd "${archive%.tar.gz}"
```

打开 `configs/runtime.env`，按需修改这三项。默认值也可直接启动。

```ini
BIND_IP=0.0.0.0
FIX_PORT=5001
REST_PORT=8080
```

```bash
./traderctl start
curl http://127.0.0.1:8080/api/instruments/
```

`start` 会校验配置并等待 FIX 和 REST 就绪。将查询地址替换为实际的监听 IP 和 REST 端口。FIX 和 REST 使用同一个 `BIND_IP`，可填写 IPv4 或 IPv6 地址。默认 `0.0.0.0` 监听所有 IPv4 接口，`127.0.0.1` 只接受本机访问。确保使用的端口在目标网络上可访问。

发布方提供的 `*.tar.gz.sha256` 可在解压前用 `sha256sum -c` 核对。解压后、编辑配置前，可在安装目录运行 `sha256sum -c SHA256SUMS` 核对包内文件。

## 运行与维护

| 命令 | 用途 |
| --- | --- |
| `./traderctl check` | 检查配置和日志目录权限 |
| `./traderctl status` | 查看当前实例状态 |
| `./traderctl stop` | 停止当前实例 |
| `./traderctl restart` | 重启并加载配置 |

停止或重启会清空内存中的订单。不同安装目录的进程状态独立，每个实例需使用独立的端口。升级时请先停止旧实例，将 `configs/` 和 `state/fix/` 一并迁入新目录，执行 `./traderctl check` 再启动。

默认安装的 FIX 收发序号存放在 `state/fix/`，显式指定 `-fix PATH` 时存放在 `PATH.seq/`。目录须可写，重启时保留，勿随日志清理。序号独立于 `Logging` 和 `PersistMessages`，保留默认配置即可。旧版没有序号文件，首次升级需双方用 `34=1, 141=Y` 重置一次。之后使用客户端下一序号和 `141=N` 续接。

每条消息更新本地文件，适用于进程重启，不保证主机突然断电时落盘。发送前先记录序号，若进程恰在记录和网络送达之间退出，客户端可用 ResendRequest 请求 GapFill。历史成交不会重放，需另行核对。

应用及控制台日志默认写入 `logs/app/`，FIX 会话日志默认写入 `logs/exchange/YYYY-MM-DD/`。启动失败时可先查看控制台和应用日志。可选的 `runtime.env` 参数如下。

- `RUST_LOG` 控制日志级别，默认 `info`。
- `APP_LOG_PATH` 指定应用和控制台日志目录，默认 `logs/app`。相对路径以安装目录为基准。
- `APP_LOG_RETENTION_DAYS` 和 `FIX_LOG_RETENTION_DAYS` 默认均为 14 天，设为 0 时禁用自动清理。
- `START_TIMEOUT` 和 `STOP_TIMEOUT` 默认均为 15 秒。

配置文件每行使用 `KEY=value`，值无需引号。同名环境变量优先。

## 品种和 FIX 会话

`configs/instruments.txt` 每行用空格分隔数字 ID 和品种代码，例如 `1 IBM`。ID 为正整数，ID 和代码各自唯一，文件至少保留一个有效品种。以 `#` 或 `//` 开头的行是注释。

`configs/qf_exchange_settings` 在各个 `[SESSION]` 中声明允许连接的 `TargetCompID`。客户端用对应的 `SenderCompID` 登录，所有接入会话共用同一个服务端 `SenderCompID`。在 `[DEFAULT]` 中可通过 `Logging=Y/N` 和 `FileLogPath` 控制 FIX 会话日志。

省略 `FIX_PORT` 时继续使用 QuickFIX 配置中的端口。此时服务端各 `[SESSION]` 的 `SocketAcceptPort` 必须一致，连接端用 `SocketConnectPort`。

在同一安装目录运行自带工具时，默认读取 `configs/qf_connector_settings`，使用 `runtime.env` 中设置的 FIX 端口和具体绑定地址。若绑定地址为通配地址，连接主机仍由 `SocketConnectHost` 指定，出厂值为 `localhost`。连接其他机器时，可用 `-fix /path/to/settings` 选择独立的会话配置。

```bash
./bin/client
./bin/playback
```

## 可选的专属账号与 systemd

如需隔离服务器账号，管理员可先创建普通用户，再将发布包交给该用户解压和运行。

```bash
sudo useradd --create-home --user-group --home-dir /home/rusttrader --shell /bin/bash rusttrader
sudo install -o rusttrader -g rusttrader -m 0644 "$archive" /home/rusttrader/
sudo -iu rusttrader
```

若需使用 systemd，先在安装目录以运行服务的普通用户执行以下命令。

```bash
./traderctl stop
./traderctl systemd-unit > systemd/rust-trader.service
```

再由管理员从同一个安装目录注册服务。

```bash
sudo install -m 644 systemd/rust-trader.service /etc/systemd/system/rust-trader.service
sudo systemctl daemon-reload
sudo systemctl enable --now rust-trader
sudo systemctl status rust-trader
```

托管后，使用 `systemctl stop rust-trader` 和 `systemctl restart rust-trader` 管理实例。RHEL/CentOS 的目标版本兼容性以对应压缩包在目标机上的验收为准。
