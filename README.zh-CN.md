# lbbs-rust —— 用 Rust 重写 LBBS

> 本文档的默认版本是英文：[README.md](README.md)。
> 这里是它的简体中文翻译，内容与英文版一致。

## 这是什么

LBBS（LeafOK BBS Daemon，C 语言，GPL-3.0-or-later，<leaflet@leafok.com>）是一个 telnet/SSH
论坛服务器。数据存放在 MySQL 和一组与配套网页版共用的文本文件里，因此 Rust 重写版保持**相同的
数据库结构、配置格式和数据文件**，可以与网页版原样并存。C 参考源码：`../lbbs`（v1.15.0）。

移植版保持 C 的行为与屏幕，一个 Rust 模块对应一个 C 文件；每个模块开头的注释写明它照着哪个
C 文件和行号范围，以及有意为之的差异。

Cargo 包 `lbbs` 编译出的可执行文件：

| 可执行文件 | 用途 |
| --- | --- |
| `bbsd` | BBS 守护进程：telnet、SSH、WebSocket |
| `innbbsd` | 独立的 NNTP 桥（`utils/innbbsd/`） |
| `phpbbd` | `backend phpbb` 的共享 phpBB worker 守护进程（`utils/phpbb/phpbbd.c`） |
| `gen_top`、`gen_section_menu`、`gen_ex_list` | 替代 `utils/bin/` 下 PHP 脚本的批量生成工具 |
| `gen_section_menu_phpbb` | 替代 `utils/bin/gen_section_menu_phpbb.php` 的 phpBB 菜单生成工具 |

## 完成情况

服务器本体已经完成：启动与信号、登录、菜单、版块与帖子列表、阅读器、编辑器、发帖/回复/修改/删除、
收藏、精华区树、花名册与资料页、站内信件、附件/文章链接页、好友列表、终端新用户注册（临时密码）、电子小鸡、加载器与文章缓存、三个生成工具以及 NNTP 桥。v1.15.0 的可插拔后端层也已完成：
`leafok` MySQL 后端与 `phpbb` 后端（`lbbs-connector-phpbb`）、共享 `phpbbd` worker 守护进程以及 phpBB 菜单生成器，
配置、行为与限制见 [PHPBB.zh_CN.md](PHPBB.zh_CN.md)。上述功能都已实现并有测试覆盖。剩余的是 Phase 2 收尾：
GBK 边角情况，以及与 C 的逐屏对照。每一轮改动的细节留在源码注释和提交历史里，不放在这里。

## 环境要求

| 项目 | 说明 |
| --- | --- |
| Rust | 1.88 或更新（`edition = "2024"`） |
| MySQL | 8.x，存放论坛数据 |
| Locale | 必须有 `en_US.UTF-8`，否则守护进程拒绝启动 |
| 平台 | 在 Linux 上开发与测试；macOS（arm64）和 Windows（GNU 工具链，测试在 wine 下）也能构建 |

## 构建、测试、运行

```bash
cargo build --release
cargo test                 # 离线套件；依赖数据库/文件的测试与 E2E 测试标了 #[ignore]
cargo fmt                  # 代码树通过 rustfmt 检查
```

在服务器根目录下运行（`bbsd` 从可执行文件往上两级寻找根目录）：

```bash
mkdir -p bin && cp target/release/{bbsd,innbbsd,phpbbd,gen_top,gen_section_menu,gen_ex_list,gen_section_menu_phpbb} bin/
cp conf/bbsd.conf.default conf/bbsd.conf        # 然后填写 db_host/db_username/db_password/db_database
for k in rsa ed25519 ecdsa; do ssh-keygen -t $k -f conf/ssh_host_${k}_key -N '' -q; done
./bin/bbsd --foreground
```

模板使用标准端口（23/22/2345）；非特权端口请设置 `bbs_port` / `bbs_ssh_port` / `bbs_ws_port`。
`bbsd`、`innbbsd` 与 `phpbbd` 支持 `--config-dir DIR`、`--data-dir DIR`、`--log-dir DIR`（默认 `conf`、
`var`、`log`）；启动时守护进程会建好 `<data-dir>/data`，并把自带的界面文本播种进去。两个实例只要数据目录
不同就能共用同一份安装（各自拥有独立的内存池、实例锁与运行时界面文本）；第二个实例还应使用自己的配置目录，
用生成工具的可选 `[data-dir]` 参数指向其数据目录，并为 systemd 安装一份在 `ExecStart` 末尾追加这三个目录选项的
实例单元。

使用默认 `leafok` 后端时，把三个生成工具放到 `bbsd` 旁边后先运行一次 `./bin/gen_top`、
`./bin/gen_section_menu`、`./bin/gen_ex_list`，生成菜单与精华区树；每个都可带可选的 `[data-dir]` 参数
（默认服务器根目录下的 `var/`）。`gen_section_menu` 只生成精华区菜单及相关数据文件，版块列表直接读取
内存池，无需预生成。使用 `backend phpbb` 时改为运行 `./bin/gen_section_menu_phpbb`；若设置了
`phpbb_daemon`，还需启动 `./bin/phpbbd`，见 [PHPBB.zh_CN.md](PHPBB.zh_CN.md)。

依赖数据库的测试需要手动开启，而且会改动真实数据库或文件：

```bash
export LBBS_REF_CONF=$PWD/conf/bbsd.conf        # 补上 db_password 的那份配置
cargo test -- --ignored
```

请把这份配置指向测试库或备份库；其中写库的测试会修改数据行。

真实进程 E2E 测试（`tests/test_e2e_bbsd.rs`）会在临时沙箱启动 `bbsd`，用 telnet、SSH、
WebSocket 客户端和模拟站点外站走完整流程。它需要一个库名包含 `test` 的 MySQL/MariaDB
数据库（测试会创建并删除自己的表）：

```bash
LBBS_TEST_DB_HOST=127.0.0.1 LBBS_TEST_DB_USER=root LBBS_TEST_DB_PASSWORD=secret \
LBBS_TEST_DB_DATABASE=test_lbbs cargo test --test test_e2e_bbsd -- --ignored --nocapture
```

Fuzz 冒烟脚本会用与 C 相同的种子语料驱动五个 Rust fuzz 目标（LML、WebSocket 帧、telnet
过滤与 GBK 转换、敏感词、文本辅助函数），每个目标运行指定秒数（默认 60 秒；语料与崩溃
产物保存在 `$OUT` 下）：

```bash
sh tests/fuzz/run.sh 30
```

INN 回归测试（`tests/test_innbbsd_inn.sh`）需要运行中的 INN、已按站点 `innbbsd` 配置的
`nntpsend`、一个包含 `innd_*` 表及对应 `innd_conf` / `innd_access` 行的测试数据库，以及
已构建的 `target/debug/innbbsd`（可用 `INNBBSD_BIN`、`BBS_CONF` 覆盖）：

```bash
BBS_CONF=/path/to/test/bbsd.conf bash tests/test_innbbsd_inn.sh
```

安装到服务器根目录（创建目录，复制可执行文件、配置模板与数据，按前缀渲染 systemd unit 和
logrotate 片段；不改动现用的 `conf/`、`log/` 与 `var/`）：

```bash
sudo make install PREFIX=/usr/local/lbbs
sudo make uninstall PREFIX=/usr/local/lbbs
```

`PREFIX`、`DESTDIR`、`BBS_USER`、`BBS_GROUP`、`SYSTEMD_UNIT_DIR`、`LOGROTATE_DIR` 与
`utils/install.sh` 的选项一致；unit 或 logrotate 目录置空就跳过对应文件。安装三个 unit：
`lbbs.service`（`bbsd`）、`lbbs-innbbsd.service`（`innbbsd`）与 `lbbs-phpbbd.service`（`phpbbd`）。

## 配置与数据

`conf/bbsd.conf` 的键（大小写不敏感，与 C 相同）：

| 分组 | 键 |
| --- | --- |
| 标识与监听 | `bbs_id`、`bbs_name`、`bbs_server`、`bbs_address`、`bbs_port`、`bbs_ssh_port`、`bbs_ws_port`（0 关闭）、`bbs_max_client`、`bbs_max_client_per_ip`、`bbs_start_dt`、`bbs_sys_id` |
| 数据库 | `db_host`、`db_username`、`db_password`、`db_database`、`db_timezone`、`db_use_tls`（默认 0；TLS 会增加内存开销） |
| phpBB 后端 | `backend`（`leafok`/`mysql`/`phpbb`）、`phpbb_worker`、`phpbb_root`、`phpbb_daemon`、`phpbb_worker_count`（1-64，默认 4）、`phpbb_batch_limit`（1-1000，默认 1000）；见 [PHPBB.zh_CN.md](PHPBB.zh_CN.md) |
| NNTP 桥 | `news_server`、`news_port`、`innd_port`、`innd_uid`、`innd_interval`、`innd_out_mode`、`innd_timeout`、`innd_peer_idle`、`innd_max_article` |

服务器根目录的布局：

- `conf/` —— `bbsd.conf`、`bbsnet.conf`、`badwords.conf`、`deny_reg.conf`、`menu.conf`；仓库只带
  `.default` 模板，现用的那份属于机器。
- `data/` —— 随程序发布的界面文本（欢迎页、帮助、EULA 等），只作播种材料；部分文本还有
  `.eaw` 版本。
- `var/` —— 生成出来的状态：菜单、`articles/<cols>/<CID>` 文章缓存、阅读位置、精华区树、
  小鸡记录、锁文件；`var/data/` 是站点自己的那份界面文本，首次启动从 `data/` 播种，之后不再
  覆盖，数据文件编辑器改的就是它。EULA 重新确认的时钟就是 `var/data/eula.txt` 的修改时间。
- `log/` —— `bbsd.log` 与错误日志。

安全须知：`db_password` 以明文存在 `conf/bbsd.conf` 里，绝不能提交或打印。`user_err_login_log`
里的登录失败记录同样包含尝试过的明文密码（为数据兼容保留了 C 的行为）。密码散列是 MySQL 的
`SHA2(plain, 256)`，没有加盐，为与网页账号兼容保持不变。`db_use_tls 0`（默认）关闭数据库 TLS；
设为 `db_use_tls 1` 时，把 MySQL 的 CA 放进 `conf/ca_cert.pem` 可校验服务器证书。

## 阅读源码

目录结构与 C 对应：`src/*.rs` 对应 `src/*.c`，`src/term/` 与 `src/innbbsd/` 分别放传输层和
NNTP 桥模块，`src/bin/` 放可执行文件入口，测试在 `tests/` 下按模块一文件。行为和 C 看起来不同时，
先读该模块开头的注释。

## 版权信息

Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com>

## 许可证

GPL-3.0-or-later。
