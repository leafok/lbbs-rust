# LBBS phpBB 后端（Rust 移植版）

英文版见 [PHPBB.md](PHPBB.md)。

`lbbs-rust` 也可以直接服务现有的 phpBB 3.3.x 论坛，无需迁移数据。phpBB 数据库始终是唯一数据源；独立的 `lbbs-connector-phpbb` 扩展与常驻 CLI worker 通过 `backend phpbb` 配置向 LBBS 提供数据。通用编译与安装步骤见 [README.zh-CN.md](README.zh-CN.md)，下面只列 phpBB 专用配置。本文档对照 C 项目的 `PHPBB.md`，其中 PHP 脚本与 `phpbbd` 换成了 Rust 可执行文件 `gen_section_menu_phpbb` 与 `phpbbd`。

## 安装与配置

connector 扩展与常驻 CLI worker 位于独立的 `lbbs-connector-phpbb` 仓库（GPL-2.0-only）；LBBS 本体仍为 GPL-3.0-or-later，通过 JSON 行协议与 worker 通信。

要求：

- 可用的 phpBB 3.3.x 站点；
- 与 phpBB 同扩展的 PHP CLI（Rust 菜单生成器**不再**要求 `mbstring`，但 connector worker 可能需要）；
- 运行 `bbsd` 的系统用户能够读取 worker 与 phpBB 文件（含 `config.php`）并连接 phpBB 数据库；
- `bbsd` / `phpbbd` 进程的 `PATH` 中有 `php`（必要时可用 `LBBS_PHP_CLI` 指定）。

### 安装 connector 扩展

将 `lbbs-connector-phpbb` 检出或发布包放到 `/path/to/lbbs-connector-phpbb`，然后在 phpBB 中启用扩展：

```bash
mkdir -p /path/to/phpBB3/ext/lbbs
ln -s /path/to/lbbs-connector-phpbb/ext/lbbs/connector /path/to/phpBB3/ext/lbbs/connector
cd /path/to/phpBB3
php bin/phpbbcli.php extension:enable lbbs/connector
php bin/phpbbcli.php cache:purge
```

若不方便使用符号链接，可将 `ext/lbbs/connector` 复制到 `/path/to/phpBB3/ext/lbbs/connector`。启用扩展会创建 `phpbb_lbbs_change_log` 表并注册记录帖子与主题变更的钩子。

### 配置 bbsd.conf

按 [README.zh-CN.md](README.zh-CN.md) 复制 `conf/bbsd.conf.default` 为 `conf/bbsd.conf`，然后设置 phpBB 项（使用不含空格的绝对路径）：

```
backend phpbb
phpbb_worker /path/to/lbbs-connector-phpbb/bin/lbbs-worker.php
phpbb_root /path/to/phpBB3
# 可选的共享 worker 守护进程；留空则保持每进程直连 worker
phpbb_daemon /path/to/lbbs/var/phpbbd.sock
phpbb_worker_count 4
phpbb_batch_limit 1000
section_list_load_interval 1
```

`phpbb_root` 会作为 `LBBS_PHPBB_ROOT` 传给 worker。`phpbb_batch_limit` 控制每次 worker 调用读取的快照/变更记录数（`1`-`1000`，默认 `1000`）；`section_list_load_interval` 是加载器轮询间隔（秒，`1`-`3600`，默认 `1`）。

`phpbb_daemon` 非空时，`bbsd` 改为连接该 Unix socket，而不再按进程启动 worker。以 `bbs` 用户运行 `bin/phpbbd`：它管理 `phpbb_worker_count` 个常驻 `lbbs-worker.php` 进程（`1`-`64`，默认 `4`），按 FIFO 顺序为每个连接服务一次请求，并以 `0660` 权限创建 socket。socket 所在目录必须已存在且 `bbs` 可写：守护进程只创建自己的数据目录（`--data-dir`，默认 `var`），因此重定位实例应把 `--data-dir DIR` 与 `phpbb_daemon DIR/phpbbd.sock` 配对使用；数据目录之外的 socket 路径不会自动创建。`phpbb_daemon` 留空时保持每进程直连 worker 模式。

### 生成菜单配置

Rust 菜单生成器安装为 `bin/gen_section_menu_phpbb`（也可直接从 `target/release/` 运行）。以 `bbs` 用户执行：

```bash
sudo -u bbs env \
  LBBS_PHPBB_ROOT=/path/to/phpBB3 \
  LBBS_PHPBB_WORKER=/path/to/lbbs-connector-phpbb/bin/lbbs-worker.php \
  /usr/local/lbbs/bin/gen_section_menu_phpbb
```

`LBBS_PHPBB_WORKER` 缺省为 `<lbbs-root>/../lbbs-connector-phpbb/bin/lbbs-worker.php`。它接受可选的 `[data-dir]` 参数（默认服务器根目录下的 `var/`），在其中写出 `menu_merged.conf`、`bbs_top.txt` 与 `bbs_top_menu.conf`。它按 phpBB 分类与版块重建主选单与版块列表（`sname` 为 phpBB 版块名，截断到 20 字节，为空时回退为 `f<forum_id>`），保留与后端无关的静态菜单，并把 phpBB 下不可用的主选单项标为 `@UNAVAILABLE`。增删版块或调整权限后需重新运行。

phpBB 模式下 TOP10 不可用，但 `bbsd` 启动时仍会加载 `var/bbs_top_menu.conf` 与 `var/bbs_top.txt`；生成器会写出格式合法的空占位文件。

### phpBB worker 守护进程（phpbbd）

`make install`（或 `utils/install.sh`）会安装 `bin/phpbbd`，Linux 下还会安装 `lbbs-phpbbd.service`。启动前检查会确认 `phpbb_daemon`、`phpbb_worker`、`phpbb_root` 与 `phpbb_root/config.php` 可读，且 worker 数量在范围内。与 `bbsd` 一起启动：

```bash
sudo systemctl enable --now lbbs-phpbbd.service
journalctl -u lbbs-phpbbd -f
```

守护进程在日志目录（`--log-dir`，默认 `log`）写 `phpbbd.log` 与 `phpbbd_error.log`，已被现有 logrotate 配置覆盖。`SIGHUP` 重新打开日志文件；配置改动需要重启。`bbsd`、`innbbsd`、`phpbbd` 三个守护进程都支持 `--config-dir DIR`、`--data-dir DIR`、`--log-dir DIR`，用于多实例部署。若 `phpbb_daemon` 留空，则 `bbsd` 使用每进程直连 worker，不需要 `phpbbd`。

完成上述 phpBB 专用步骤后，按 [README.zh-CN.md](README.zh-CN.md) 生成 SSH 主机密钥并启动 `bbsd`。

## 行为与限制

- 用户用 phpBB 帐号通过 Telnet 或 SSH 登录；`guest` 可用。终端注册（`new`）与资料编辑被禁用并引导到 phpBB 网页端。拥有任意 ACP（`a_*`）权限的 phpBB 用户（含创始人）获得 LBBS 系统管理员权限，可进入管理菜单；其他用户仅获得版块级权限。
- 版块/文章浏览、初始快照与基于变更日志的增量更新（含首帖改根、分割/合并、主题移动）、发帖、回复、编辑与删除均通过 phpBB API 完成，并带上 phpBB 用户权限和终端客户端 IP。
- 附件元数据同步到 LBBS 文章元数据与缓存；附件下载链接由当前后端生成（leafok 为 `/bbs/dl_file.php?aid=…`，phpBB 为 `<board_url>/download/file.php?id=…`）。
- 在线状态写入 phpBB sessions 表与用户最后活动时间；注册/在线用户列表从 phpBB 加载并由加载器刷新；阅读状态写入 `topics_track`/`forums_track`，主题收藏写入 `bookmarks`，好友写入 `zebra`。
- phpBB 模式下不可用的 LBBS 原生功能返回“该功能在当前后台模式下不可用”：站内信件、资料编辑、精华区与十大热门话题，生成的菜单会相应标注。
- phpBB 帖子文本/BBCode 会转换后在 LBBS 显示；写入内容按原样提交给 phpBB，LBBS 不把 LML 转成 BBCode。
- `phpbb_lbbs_change_log` 由扩展追加；其 cron 任务 `cron.task.lbbs.prune_change_log` 清理过期行（默认保留 86400 秒），低流量站点应定期运行 `php bin/phpbbcli.php cron:run`。
- phpBB 批量导入或大规模数据变更后，运行 `ANALYZE TABLE <prefix>posts, <prefix>topics, <prefix>users, <prefix>forums;`。

## 测试

`cargo test` 使用模拟 worker 离线覆盖 phpBB 桥接：`tests/test_phpbbd.rs` 驱动 `phpbbd` 协议（常驻 worker 复用、分片请求、FIFO 调度、背压、stderr 日志、崩溃/断连恢复以及 `PhpbbClient` 的守护进程传输），`tests/test_gen_section_menu_phpbb.rs` 检查菜单生成器的解析与输出。连接真实 phpBB 的端到端测试使用 C 参考树（`../lbbs`）中的 `tests/test_e2e_phpbb`，并设置 `LBBS_PHPBB_ROOT`、`LBBS_PHPBB_WORKER`、`LBBS_PHPBB_TEST_USER` 与 `LBBS_PHPBB_TEST_PASS`。
