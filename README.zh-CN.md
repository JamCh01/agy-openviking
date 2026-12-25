<div align="center">
  <img src="assets/logo.svg" alt="agy-openviking logo" width="96" height="96" />
  <h1>agy-openviking</h1>
  <p>用 Rust 编写的插件，让 Google Antigravity CLI（<code>agy</code>）用上 OpenViking 的长期记忆和分层的 <code>viking://</code> 上下文文件系统。不需要 Node.js。</p>

  <p>
    <a href="https://github.com/JamCh01/agy-openviking/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/JamCh01/agy-openviking/ci.yml?branch=main&label=CI&logo=github" alt="CI Status" /></a>
    <a href="https://github.com/JamCh01/agy-openviking/releases"><img src="https://img.shields.io/github/v/release/JamCh01/agy-openviking?logo=github" alt="GitHub Release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License: Apache-2.0" /></a>
    <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-2021_Edition-DEA584?logo=rust&logoColor=white" alt="Rust 2021 Edition" /></a>
  </p>

  <p>
    <a href="README.md">English</a> | <strong>简体中文</strong> | <a href="README.zh-TW.md">繁體中文</a> | <a href="README.ja.md">日本語</a>
  </p>
</div>

---

## 目录

- [背景](#背景)
- [安装](#安装)
- [使用与配置](#使用与配置)
- [架构与组件](#架构与组件)
- [与官方插件的对比](#与官方插件的对比)
- [相关项目](#相关项目)
- [维护与贡献](#维护与贡献)
- [许可证](#许可证)

## 背景

[OpenViking](https://github.com/volcengine/OpenViking) 把智能体的长期记忆、团队文档、可复用的技能和编译后的架构规则放在同一个虚拟文件系统 `viking://` 里。内容分层存放，智能体可以由浅入深地读：**L0（摘要）-> L1（概览）-> L2（全文）**。

`agy-openviking`（`ov-agy`）用上了 agy 的全部五种扩展方式，把 OpenViking 接入 Google Antigravity CLI（`agy`）：**MCP 服务、生命周期钩子、子 Agent、技能和规则**。它是单个 Rust 原生二进制文件，**运行时不需要 Node.js，也不需要 Python**。

- **不妨碍 agy。** `PreToolUse` 在每次文件操作之前运行，`Stop` 在每轮结束时运行。这两个钩子同步执行，不启动异步运行时，自身耗时 `< 1 ms`。所有钩子都会捕获网络超时和配置错误，以退出码 `0` 返回安全的兜底 JSON，所以 OpenViking 离线时 `agy` 照常工作。
- **每轮提问只召回一次。** 一轮中的第一次模型调用根据当前提问和对话步骤召回。工具循环（`invocationNum > 0`）和模型回复后的唤醒都跳过召回。
- **同一个仓库，检出到哪里都算同一个。** 链接的 Git worktree 会顺着 `gitdir:` 和 `commondir` 找到共享的 `.git/config`；SSH（`git@github.com:Org/Repo.git`）和 HTTPS（`https://github.com/Org/Repo.git`）两种远端地址得到相同的仓库 `peer` 标识。
- **不会把召回的记忆当成新记忆再存一遍。** 独立的后台 worker 在保存一轮对话之前，先去掉注入的 `<openviking-context>`、`<openviking-session>` 和 `<available-skills>` 块。
- **服务端断线时，消息先排队。** 没发出去的消息写入 JSONL 格式的预写日志 `wal/<scope>/pending.jsonl`（用 `fs4` 加锁，上限 `10 MiB`），服务端恢复后再发送。

## 安装

### 前置条件

1. macOS 或 Linux 上的 **Google Antigravity CLI（`agy`）**。Intel Mac 没有预编译的二进制文件，需要[从源码构建](#从源码构建本地开发)。Windows 未经测试：钩子和 MCP 服务都通过 `sh ./scripts/ov-agy` 启动，所以 Git for Windows 自带的 `sh` 必须在 `PATH` 中（安装时选择 “Use Git and optional Unix tools from the Command Prompt”）。
2. **OpenViking 服务端**，在本机运行（`http://127.0.0.1:1933`），或能通过 HTTPS 访问。
   - **空闲提交**：agy 没有会话结束事件，闲置的对话要靠服务端来提交。这需要 OpenViking 0.4.14 或更高版本，并在它的 `ov.conf` 中设置 `"memory": {"session_auto_commit": {"enabled": true}}`。
   - **TLS**：`ov-agy` 使用 rustls，信任内置的 Mozilla 根证书和操作系统的证书库（macOS 钥匙串、Linux CA 证书包、Windows 证书存储；设置 `SSL_CERT_FILE` / `SSL_CERT_DIR` 后，用它们代替系统证书库）。私有 CA 不在证书库里时，把 `OPENVIKING_CA_CERTS` 指向它的 PEM 文件。服务端用自签名证书时，指向这张证书，它的 `subjectAltName` 里要有服务端的主机名。证书被拒绝时，`ov-agy doctor` 会说明原因。

### 一行命令远程安装

```bash
agy plugin install https://github.com/JamCh01/agy-openviking
```

agy 的 `/plugin` 市场只列出 Google 精选的目录，所以本插件要从 GitHub 仓库安装，也可以从本地目录安装（见下文）。

> [!NOTE]
> OpenViking 官方也提供 Antigravity 集成，即 `openviking-memory` 插件（`curl -fsSL https://openviking.ai/install | bash -s -- --harness antigravity`）。两个插件只装一个。如果都装了，每一轮都会召回和采集两次，分别写入 `agy-…` 和 `ag-…` 会话，agy 也会把每个 OpenViking 工具列出两遍。`ov-agy doctor` 会报告第二个集成，包括你自己写在 `~/.gemini/config/mcp_config.json` 里的 OpenViking 服务端。
>
> - 卸载官方插件：`curl -fsSL https://openviking.ai/install | bash -s -- --uninstall --yes --harness antigravity`
> - 卸载本插件：`agy plugin uninstall openviking`

如果没有本地编译的版本，`./scripts/ov-agy` 第一次启动时会下载预编译的二进制文件：

1. 从 `.antigravity-plugin/plugin.json` 读取插件的 `version`。
2. 把对应版本和平台的压缩包（`aarch64-apple-darwin`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl` 或 `x86_64-pc-windows-msvc`）下载到单独的临时目录。
3. 用 `checksums.txt` 校验压缩包的 **SHA-256**。
4. 用原子重命名（`mv -f`）把可执行文件放到 `${PLUGIN_DATA}/bin/ov-agy-v<version>`，这样 `mcp-proxy` 和 `SessionStart` 同时启动也不会冲突。

MCP 服务会等下载完成，钩子不等，因为旧版 agy（CLI 早于 1.5.25，桌面 App 早于 2.39.0）在 `PreToolUse` 钩子超时后会判定工具调用失败。二进制文件缓存好之前，每个钩子都立即返回（`PreToolUse` 返回 `ask`，其余返回 `{}`），并只在后台启动一次下载。

### 更新

agy 不会更新插件，所以新对话开始时，`ov-agy` 会在后台向 GitHub 查询最新版本：每天最多一次，查询失败时每小时最多一次。有新版本时，对话开头会有一行提示，每天最多一次。这行只有你能看到，模型看不到。`ov-agy status`、`ov-agy doctor` 和状态栏也会显示新版本。安装新版本：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy update
```

这条命令先下载新的二进制文件，校验 SHA-256 并试运行，再让 agy 安装这个版本。agy 会替换整个插件目录，所以如果你在里面改过或添加过内容，命令会停下来。任何一步失败，原来的版本都会保留。已经打开的对话，可能要到结束才会换用新的 MCP 服务。加上 `--check`，命令只显示最新版本是哪个。

平时自动做什么，由个人配置中的 `updates` 或环境变量 `OPENVIKING_UPDATES` 决定：

- `notify`（默认）：提示有新版本。
- `auto`：还会在后台安装，并在下一个对话开头告诉你。这样，新版本的代码在你看过之前就会在你的机器上运行。主版本号变化时只提示，不自动安装。
- `off`：不查询新版本。`ov-agy update` 仍然可用。

仓库内的配置文件不能设置它。查询时只告诉 GitHub 你现在的版本。从源码构建的插件不会查询，`update` 也不会替换它。0.4.1 及更早的版本不能自己更新，请重新运行一次上面的安装命令。要退回旧版本，就指定它的标签，例如 `agy plugin install https://github.com/JamCh01/agy-openviking/tree/v0.4.1`。如果用的是 `auto`，先改掉这个设置，否则又会更新到最新版本。

### 受限网络与镜像

在中国大陆、企业内网或隔离网络中，把 `OPENVIKING_RELEASE_BASE_URL` 设为 GitHub Release 文件的镜像或代理地址，其中的 `{version}` 代表版本号。该地址下要有 `ov-agy-v<version>-<target>.tar.gz` / `.zip` 和 `checksums.txt`：

```bash
export OPENVIKING_RELEASE_BASE_URL="https://mirror.example.com/JamCh01/agy-openviking/releases/download/v{version}"
```

如果地址里写的是固定版本，`ov-agy` 就找不到新版本的文件，也不会提示更新。查询新版本和 agy 的安装仍要访问 github.com。

### 从源码构建（本地开发）

需要稳定版 Rust 工具链（`cargo`，Rust 2021 edition）：

```bash
git clone https://github.com/JamCh01/agy-openviking.git
cd agy-openviking
cargo build --release
agy plugin validate --strict .
agy plugin install .
```

插件目录里有 `target/release/ov-agy`（或 `target/debug/ov-agy`）时，`./scripts/ov-agy` 直接运行它，不下载任何东西。

## 使用与配置

### 快速配置（`~/.openviking/ovcli.conf`）

插件的 setup 命令会询问服务地址和密钥，向服务端验证（能连通、密钥有效、不是 Root Key），然后合并写入 `~/.openviking/ovcli.conf`。原来的文件保留为 `ovcli.conf.bak-<time>`，两个文件的权限都是 0600：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy setup
# without prompts, keeping the key out of shell history:
printf '%s\n' "$OV_KEY" | ~/.gemini/config/plugins/openviking/scripts/ov-agy setup --url https://ov.example.com --api-key-stdin --yes
```

`--dry-run` 显示合并后的文件，其中的密钥已隐去；`--no-verify` 跳过服务端检查。OpenViking CLI 的 `ov config` 写入的是同一个文件。如果要手工编写，创建 `~/.openviking/ovcli.conf`（`chmod 600`）：

```json
{
  "url": "http://127.0.0.1:1933",
  "api_key": "your-user-or-admin-api-key",
  "plugin": {
    "antigravity": {
      "enabled": true
    }
  }
}
```

> [!WARNING]
> **不要把 `server.root_api_key` 用于 `/mcp`。** OpenViking 只允许用这个密钥（写在 `ov.conf` 中）做集群管理，用它访问 `/mcp` 和租户记忆接口会被拒绝，返回 `403 Forbidden`。请用 `ov config` 配置 **User**（或租户 **Admin**）API 密钥，或者连接 `127.0.0.1:1933` 上免鉴权的本地 OpenViking。

### 命令

| 命令 | 作用 |
| :--- | :--- |
| `ov-agy doctor` | 检查安装、配置、服务端和近期活动，并给出每个问题的修复方法。同一个 agy 里还有第二个 OpenViking 集成时，也会提示。 |
| `ov-agy status` | 用一屏显示插件当前在做什么。 |
| `ov-agy statusline` | 输出一行文字，供 agy 的状态栏显示（见下文）。 |
| `ov-agy setup` | 把验证过的服务地址和密钥写入 `ovcli.conf`（见上文）。 |
| `ov-agy update` | 安装插件的最新版本。加上 `--check` 只显示最新版本是哪个（见[更新](#更新)）。 |
| `ov-agy recall [问题]` | 按自动召回的方式搜索一次，并说明结果（见[检查召回与提取](#检查召回与提取)）。 |
| `ov-agy learned [id]` | 显示一个对话的每次提交新增、修改、删除了哪些记忆（见[检查召回与提取](#检查召回与提取)）。 |
| `ov-agy retry [id]` | 列出没能提取出记忆的提交；加上 `--yes` 就让服务端重新提取。 |
| `ov-agy forget [id]` | 显示 OpenViking 保存了一个对话的哪些内容；加上 `--yes` 就删除它们（见[删除已保存的对话](#删除已保存的对话)）。 |
| `ov-agy import [id]` | 列出插件从未采集过的 agy 对话；加上 `--yes` 就把它们发送到 OpenViking（见[导入旧对话](#导入旧对话)）。 |
| `ov-agy redact <文件>` | 输出一段文本经过凭证脱敏后的样子。 |
| `ov-agy rule-search` | 列出适用于某个任务的团队规则（编译后的），供 `/ov-rule-search` 技能使用。 |

在终端里运行时，写启动器的完整路径：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy doctor
~/.gemini/config/plugins/openviking/scripts/ov-agy doctor --json
~/.gemini/config/plugins/openviking/scripts/ov-agy status
~/.gemini/config/plugins/openviking/scripts/ov-agy status --host desktop
```

agy 的 CLI、桌面 App 和 IDE 各有一份插件数据。`doctor` 和 `status` 默认读取最近使用的那一份；在对话中运行时，读取保存该对话的那一份。用 `--host cli`、`desktop`、`ide` 或 `all` 可以指定；插件没有在该产品中运行过时，退出码是 2。

`doctor` 的检查结果标为 ok/info/warn/fail，分五部分：

- **插件安装**：manifest、最近一次更新查询、钩子、启动器、MCP 条目、是否在 agy 中启用、其他 OpenViking 集成。
- **配置**：来源、url 检查、隐去的密钥、Root Key 误用检查、peer、开关、代理变量、TLS 根证书。
- **服务端**：`/health` 以及密钥对应的身份、`/ready`、`/api/v1/system/status`、试读 `viking://~/memories`、MCP `tools/list`。如果服务端就在本机，还会检查 `ov.conf` 中只有插件才读取的设置和让空闲提交保持关闭的设置，以及它的端口上有没有程序在监听。
- **记忆提取**：最近 7 天的提交中，提取成功、失败和仍在进行的各有多少，以及失败的原因。
- **近期活动**：最近一次注入、召回以及给出结果的路径、采集、离线队列、调试日志中的钩子错误。

有检查失败时，文本报告的退出码是 1。`--json` 的退出码是 0，并带有 `ok` 字段。

`statusline` 用于 agy CLI 的状态栏。它输出一行文字，例如 `OpenViking capturing · recall 4 memories, 0.8 s`：当前对话是否在采集、最近一次召回找到了什么、离线队列中有多少条在等待发送，以及插件有没有可以安装的新版本。它只读取本地文件。要启用，把下面的内容加入 `~/.gemini/antigravity-cli/settings.json`：

```json
{
  "statusLine": {
    "type": "command",
    "command": "sh ~/.gemini/config/plugins/openviking/scripts/ov-agy statusline",
    "stack_with_default": true
  }
}
```

### 检查召回与提取

`ov-agy recall "<问题>"` 用当前目录的配置搜索一次，方式与你在 agy 里发送这段文字时的自动召回相同。它输出实际发出的查询、每条结果的分数和来源（本项目、其他项目或共享）、舍弃了什么，以及用时。如果自动召回不会为这条消息搜索，它会说明原因。加上 `--show`，还会输出 agy 会收到的文本。召回关闭时也可以用这条命令。这次搜索不属于任何对话：不在服务端留下会话，也不写本机文件，对话中已经给过的记忆也不会被排除。

每次提交之后，OpenViking 会在后台从新消息中提取记忆。`ov-agy learned <id>` 按提交列出一个对话新增、修改、删除了哪些记忆；加上 `--diff` 还会显示改动的行。不写 id 时，它取正在进行的对话；没有的话，就列出最近的对话。

提取可能失败，例如服务端使用的语言模型达到了限额。服务端不会自己重做，之后的提交也只处理它自己的消息。`ov-agy doctor` 统计最近 7 天的失败次数，`ov-agy retry` 列出这些提交和失败的原因（`--days N` 可以往前多查几天）。如果原因是模型的输出上限，两个命令都会写出要改的服务端设置。加上 `--yes`，服务端就重新提取它们，从最早失败的开始，一次一个（需要 OpenViking 0.5.4 及以上）。每个提交要调用几次模型，花几分钟；`--limit N` 表示做完 N 个就停。遇到下一个提交同样会碰到的错误，例如限流、额度用完或密钥被拒绝，命令也会停下；连续失败两次同样停下。

OpenViking 0.6.0 起可以删除若干天没有使用的会话，但只在有人提出请求时才删（`ov task emit --task-type directory_expire`），不会自己删。删除之后，`learned` 和 `forget` 会说明会话已经不在了，以及可能的原因；`retry` 找不到它的提交，`forget --memories` 也无法再判断哪些记忆来自它。对话继续时，插件会重新创建会话。

### 导入旧对话

`ov-agy import` 处理插件从未采集过的 agy 对话，例如安装插件之前的那些：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy import         # 列出可以导入的对话，不发送任何内容
~/.gemini/config/plugins/openviking/scripts/ov-agy import --yes   # 把最早的 5 个发送到 OpenViking
```

`--limit N` 改变个数，`--folder DIR` 只处理在这个目录及其子目录中进行的对话，`import <id> --yes` 只导入你指定的对话。每发送一个对话，命令都会等 OpenViking 提取完它的记忆，再发送下一个。每次提取要调用几次模型，花几分钟；提取失败时，命令停下的条件与 `ov-agy retry` 相同。之后你在导入过的对话里继续工作，新的内容照常采集。

导入使用你当前的配置，与平时的采集一样：私密轮次不会发送，关闭了采集的目录会跳过，开启 `redactSecrets` 时会先去掉凭证。含 `{branch}` 的事件标签不会加上，因为当时所在的分支已经无从得知。以下对话不会导入：所在目录已经不存在的（无法判断属于哪个项目）、子 Agent 的、最近 30 分钟内有变化的，以及 OpenViking 已经有的。列表会写明每种各有多少个。

### 技能与子 Agent

- **`/ov-doctor`**：运行 `ov-agy doctor`，检查插件的状态和配置。
- **`openviking-memory` 和 `openviking-skills`**：由模型自己调用，与 Codex 和 Claude Code 插件相同。前者说明怎样在上下文搜索、`find`、列表搜索和 `grep` 之间选择，怎样读取 `viking://` URI，什么时候该写入、什么时候不该，以及记忆存放在哪里。后者说明怎样查找、使用、创建、共享和迁移存放在 OpenViking 中的技能。
- **`/ov-ingest`**：把网页文档、本地规范或 Git 仓库导入 `viking://resources/...`（`add_resource`），或把可复用的技能打包导入（`add_skill`），并跟踪异步的 L0/L1 索引任务，直到完成。
- **`/ov-experience`**：排查故障时用。它用 `find` 或 `search` 搜索 `viking://~/memories/experiences`，再用 `read` 读取最多三条匹配经验的全文，标准 `viking://` URI 原样传递。
- **`/ov-rule-search`**：在修改不熟悉的模块、公共接口或安全边界之前用。它运行 `ov-agy rule-search`，用插件自己的凭证把任务发给 `POST /api/v1/rules/search`，列出适用的团队约束（`applies_when` / `exception` 条件）。如果返回不完整，技能会先读取被遗漏的规则，再开始行动。OpenViking 0.5.10 移除了技能以前使用的 MCP `rule_search` 工具；这个接口比 0.5.10 更早，输入与该工具相同。
- **`/ov-forget`**：从 OpenViking 中删除一个对话。它先列出 `ov-agy forget` 会删除什么，问你要不要连记忆一起删，你回答之后才删除。
- **`viking-navigator` 子 Agent**：需要大范围查阅 `viking://resources` 或 `viking://~/memories` 时，可以让 `agy` 委派给它。它先看 L0 `.abstract.md` 和 L1 `.overview.md` 摘要来筛选，再有选择地读 L2 原文。

### 不想存入记忆的内容

默认情况下，每个完成的轮次都会被采集。有内容不想存入记忆时：

- **一条消息和它的回答**：在消息中的任意位置写上 `#nomem`。这一轮不会召回，也不会保存任何内容，包括这条消息、回答、工具调用，以及这一轮中启动的子 Agent。回答之后会显示一行确认。下一条消息照常采集，即使发送时 agy 还在处理那条私密消息。agy 自己的上下文里仍留着这一轮，所以之后的回答有可能重复其中的内容。
- **整个项目**：在 `<repo>/.openviking/config.local.json` 中写入 `{"capture": {"enabled": false}}`。只想对某一次启动的 agy 生效时，设置 `OPENVIKING_BYPASS_SESSION=1`。
- **只去掉密码和密钥**：开启[凭证脱敏](#凭证脱敏)。

### 删除已保存的对话

`ov-agy forget` 删除 OpenViking 保存的某个对话。在 agy 里用 `/ov-forget`，在终端里直接运行命令：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy forget        # 列出最近的对话
~/.gemini/config/plugins/openviking/scripts/ov-agy forget <id>   # 查看保存了一个对话的哪些内容
```

这两条命令都不会改动任何东西。第二条会在结尾列出用来删除的命令：

- `forget <id> --yes`：删除这个对话的会话、它的子 Agent 会话，以及它们在离线队列中的轮次。此后本机的所有 agy 产品都不再采集这个对话。
- `forget <id> --yes --memories`：同时删除这个对话创建的记忆。要不要删记忆，得先决定：会话删除之后，就查不到有哪些记忆了。

可能含有其他对话内容的记忆会保留，并在输出中列出；你仍可以让 agy 逐条删除。如果 OpenViking 在处理这个对话时精简、合并或删除过任何记忆，这个对话创建的记忆就全部保留。模型用 MCP `remember` 工具存入的内容也会保留。后来的对话如果只是重复了某个事实，不会在那条记忆里留下痕迹，所以那条记忆照样会被删除。

删除后无法恢复。agy 自己保存的对话仍留在你的电脑上。某一步失败时，命令会说明还剩什么，退出码是 1；再运行一次即可完成。

### 凭证脱敏

默认关闭。用 `OPENVIKING_REDACT_SECRETS=true` 或个人配置中的 `redactSecrets` 开启；仓库内的配置文件不能设置它。开启后，采集的消息、工具调用及其结果、离线队列（包括更早入队的条目）、召回查询和规则检索，都会在写入或发送之前去掉这些凭证：

- 命令行中的密码（`-p`、`--password`、`sshpass`、`mysql -p…`、`curl -u`、`openssl pass:`）；
- 在密码提示符下输入的内容，包括你在消息里告诉模型、由它输入的密码；
- 机密的环境变量和配置赋值，以及 `user:pass@host`；
- `Authorization`、Bearer 和 API 密钥请求头；
- 已知格式的令牌（GitHub、GitLab、Slack、OpenAI 和 Anthropic、AWS、Google、Stripe、npm、PyPI、Hugging Face、JWT）；
- 私钥块；
- “password is …”和“密码是 …”这类陈述；
- 已配置的 OpenViking 密钥，以及机密的额外请求头。

识别出的值，在没有任何标记表明它是机密的地方也会去掉：同一批次的其他位置、之后的消息，以及这个对话的子 Agent。太短的值和普通单词除外，因为正常文字里也会有它们。为此 `ov-agy` 最多读取对话最近的 2 MiB；在那之前出现的密码，只在符合上面某条规则的地方去掉。

代码、`$DB_PASSWORD` 或 `<password>` 这类占位符、哈希值、ID 和测试输出保持原样。

想看它会怎样处理一段文本，运行 `ov-agy redact <文件>`（`-` 表示读取标准输入）。它输出脱敏后的文本，并在标准错误输出中列出每一类替换了多少处。无论脱敏是否开启都能用。

### 配置优先级

`OPENVIKING_CREDENTIAL_SOURCE=auto`（默认）时，`ov-agy` 按下面的顺序确定各项设置，越靠前优先级越高：

1. **进程环境变量**（`OPENVIKING_*`）
2. **工作区本地覆盖**：`<repo>/.openviking/config.local.json`
3. **工作区共享配置**：`<repo>/.openviking/config.json`
4. **OpenViking CLI 配置**：`~/.openviking/ovcli.conf`（或 `OPENVIKING_CLI_CONFIG_FILE`），包括 `plugin.antigravity.*` 和 `plugin.*`
5. **OpenViking 服务端配置**：`~/.openviking/ov.conf`（或 `OPENVIKING_CONFIG_FILE`），包括 `server.*` 和 `antigravity.*`
6. **内置默认值**：`http://127.0.0.1:1933`。如果两个配置文件都不存在，也没有设置 `OPENVIKING_MEMORY_ENABLED`，插件就保持静默关闭，没有额外开销。

仓库里的 `.openviking/config.json` 和 `.openviking/config.local.json` 任何人都能提交，所以这两个文件只能设置 `peer.{id,source}`、`recall.{enabled,peer_scope,dedup_turns,max_items,score_threshold}`、`capture.{enabled,commit_token_threshold,event_tags}`、`bypass.session_patterns` 和 `usage.{view,output}`。`~/.openviking/workspaces/` 中的个人登记条目可以设置相同的键；对它所指的仓库，它的优先级高于这两个文件。

过滤规则、调试日志、超时等其他行为只从个人配置或环境变量读取，服务地址、API 密钥、账号和用户也是如此。`ov-agy doctor` 会列出每个被忽略的键。离线队列按这些连接信息和 peer 分开存放。旧版的 `wal/pending.jsonl` 保留下来，供手工恢复。

### 环境变量

| 环境变量 | 默认值 | 说明 |
| :--- | :--- | :--- |
| `OPENVIKING_MEMORY_ENABLED` | 自动（看有没有配置文件） | 插件总开关（`1`/`true`/`yes`/`on` 开启，`0`/`false`/`no`/`off` 关闭）。 |
| `OPENVIKING_CREDENTIAL_SOURCE` | `auto` | 凭证从哪里读取：`auto`、`cli`（仅配置文件）或 `env`（仅环境变量）。 |
| `OPENVIKING_URL` / `OPENVIKING_BASE_URL` | `http://127.0.0.1:1933` | OpenViking HTTP 服务端基础地址。 |
| `OPENVIKING_MCP_URL` | `{base_url}/mcp` | 覆盖 Streamable HTTP MCP 端点地址。 |
| `OPENVIKING_API_KEY` / `OPENVIKING_BEARER_TOKEN` | *(空)* | User 或租户 Admin 的 API 密钥，以 `Authorization: Bearer` 发送。 |
| `OPENVIKING_ACCOUNT` | *(空)* | trusted 模式使用的账号，以 `X-OpenViking-Account` 发送。 |
| `OPENVIKING_USER` | *(空)* | trusted 模式使用的用户，以 `X-OpenViking-User` 发送。 |
| `OPENVIKING_AUTH_MODE` | `api_key`；设置了账号或用户时为 `trusted` | `trusted` 发送账号和用户请求头；`api_key` 模式下身份仅由密钥决定。 |
| `OPENVIKING_EXTRA_HEADERS` | *(空)* | 额外请求头的 JSON 对象，供服务端前方的网关使用（例如 Cloudflare Access）。`Authorization`、`X-API-Key`、`Accept`、`Content-Type` 和 MCP 请求头不能被覆盖。 |
| `OPENVIKING_CA_CERTS` | *(空)* | 额外信任的证书（PEM 证书包），叠加在内置 Mozilla 根证书和系统证书库之上：私有 CA 的证书，或服务端自己的自签名证书。也可在 `ovcli.conf` 的 `plugin.antigravity` 块中设置 `caCerts`；未设置时回退到 Node 版 OpenViking 插件读取的 `NODE_EXTRA_CA_CERTS`。仓库内的配置文件不能设置它。 |
| `OPENVIKING_PEER_ID` | 自动（Git 远端或目录名） | 直接指定仓库的 peer 标识（`X-OpenViking-Actor-Peer`）。 |
| `OPENVIKING_PEER_SOURCE` | `git` | 未设置 peer 标识时的推导方式：`git`（`origin` 远端，否则取仓库根目录）、`cwd`、`none`，或包含 `{git_remote}`、`{git_root}`、`{cwd}`、`{dir}` 和 `{harness}` 的模板。 |
| `OPENVIKING_HOME` | `~/.openviking` | OpenViking 配置和日志的根目录。 |
| `OPENVIKING_CLI_CONFIG_FILE` | `~/.openviking/ovcli.conf` | OpenViking CLI 配置文件（JSON）的路径。 |
| `OPENVIKING_CONFIG_FILE` | `~/.openviking/ov.conf` | OpenViking 服务端配置文件（JSON）的路径。 |
| `OPENVIKING_PLUGIN_DATA` / `OPENVIKING_STATE_DIR` | `~/.openviking/agy-plugin` | 存放会话状态、文件锁、离线队列 `wal/<scope>/pending.jsonl` 和已缓存二进制文件的目录。 |
| `OPENVIKING_TIMEOUT_MS` | `15000` | HTTP 请求超时，单位毫秒（`500`–`300000`）。 |
| `OPENVIKING_AUTO_RECALL` | `true` | 在 `PreInvocation` 中为每轮提问自动召回上下文。 |
| `OPENVIKING_AUTO_CAPTURE` | `true` | 在 `Stop` 时后台采集对话，并在 `SessionStart` 时运行空闲补扫。 |
| `OPENVIKING_RECALL_LIMIT` | 服务端预设 | 明确设置的值（1–50）会按权重分配给六类编程来源，每类至少一项。旧版 `find` 默认取 6 项。 |
| `OPENVIKING_RECALL_MAX_TOKENS` | 服务端默认 | 上下文召回的 token 预算（64–32000）。按每个 token 4 个字符换算（未设置时按 1600 token），也限制回退到 `/recall` 和 `find` 时注入的长度。 |
| `OPENVIKING_RECALL_COMPRESS` / `OPENVIKING_RECALL_REWRITE` | 关闭 | 设为 `server` 或 `auto` 启用服务端改写（配置项为上游使用的 `recallCompress`，或旧名 `recallRewrite`；agy 没有本地压缩器，所以 `client` 不会启用改写）。改写总是使用长提示的召回时限。 |
| `OPENVIKING_RECALL_COMPRESS_MAX_BULLETS` | 服务端默认 | 改写的要点条数上限（`1`–`20`），仅在启用改写时作为 `rewrite_max_bullets` 发送。 |
| `OPENVIKING_RECALL_TIMEOUT_MS` | *（未设置）* | `PreInvocation` 中短提示最多等召回多久（`1000`–`25000`）。不设置时和长提示一样久，服务端慢也等得到结果。召回超时后的五分钟内是 3.8 秒，服务端一有应答就恢复，所以卡死的服务端不会拖住每个提示。 |
| `OPENVIKING_RECALL_LONG_TIMEOUT_MS` | `15000` | 长提示的召回时限（`1000`–`25000`，不低于已设置的短提示时限）。服务端经常超过这个时间时，可以调大。短提示的时限更短时，时限从 500 字符时的短时限线性增加到 4000 字符时的这个值；一个 CJK 字符按三个字符计。服务端需要这些时间：在生产服务端上，4000 字符以上的提示要 4–7 秒，有一次达到 9.4 秒。提示总是整段搜索，因为每次测试中，截短后的查询召回的记忆都不一样。 |
| `OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS` | *（未设置）* | 所有提示共用的固定时限（上游名称为 `recallContextTimeoutMs`；`1000`–`25000`，`0` 表示沿用上面的规则）。任何时限都会在钩子 27 秒的预算耗尽前 1 秒截止。 |
| `OPENVIKING_RECALL_EVENTS_DECAY_PROTECTION` | `30d` | 事件记忆在最后一次更新后的这段时间内分数不衰减，之后才开始衰减（取值为 `off`，或 `7d`、`12h` 这样的时长）。 |
| `OPENVIKING_RECALL_QUERY_EXPANSION` | `off` | `auto` 或 `off`。服务端的查询扩展会让每次召回变慢，所以除非你指定模式，或把 `OPENVIKING_RECALL_TIMEOUT_MS` 设为 10 秒以上，召回都会发送 `off`。开启扩展时，召回会多等 5 秒，这是服务端给这一步设定的上限。 |
| `OPENVIKING_RECALL_ON_ERROR` | `false` | 实验性功能（个人配置中的 `recallOnError`；仓库内的配置文件不能设置它）。模型执行的命令以非零码退出并输出了错误信息时，`ov-agy` 会在模型进行下一步之前，用这条命令和其中的错误行搜索你的经验记忆，把提到相同词语的最多 3 条给模型看。每个对话最多搜索 5 次，同一个错误只搜一次，每次最多等 2 秒；子 Agent、私密轮次，以及关闭自动召回时都不搜索。命令和其中的错误行会发送到你的 OpenViking 服务端；开启 `redactSecrets` 时会先去掉凭证。 |
| `OPENVIKING_SKILL_EXPERIENCE` | `false` | 实验性功能（个人配置中的 `skillExperience`；仓库内的配置文件不能设置它）。模型打开某个技能的 `SKILL.md` 时，`ov-agy` 会在模型进行下一步之前，为这个技能搜索你的经验记忆，把提到这个技能、或与其名称和描述有两个相同特征词的最多 3 条给模型看。每个对话最多搜索 5 次，同一个技能只搜一次，每次最多等 2 秒；子 Agent、私密轮次，以及关闭自动召回时都不搜索。技能的名称和描述会发送到你的 OpenViking 服务端；开启 `redactSecrets` 时会先去掉凭证。 |
| `OPENVIKING_NO_AUTO_INJECT` | `false` | 跳过启动块（画像、记忆索引、技能清单）。逐轮召回仍保持开启。 |
| `OPENVIKING_PROFILE_TOKEN_BUDGET` | `10000` | 启动画像和记忆索引的 token 预算（`500`–`50000`）。 |
| `OPENVIKING_SKILL_CATALOG` | `true` | 在启动块中包含 `<available-skills>` 技能清单。 |
| `OPENVIKING_SKILL_CATALOG_TOKEN_BUDGET` | `1200` | 技能清单的 token 预算；描述放不下时只保留名称。 |
| `OPENVIKING_RESOURCE_INDEX` | `false` | 在启动块中列出 OpenViking 已索引的文档和仓库（个人配置中的 `resourceIndex`；仓库内的配置文件不能设置它）：与当前仓库同名的在前，其余从新到旧，最多 20 条、1500 字符。放不下时由记忆索引让出空间，最多让出 `OPENVIKING_SESSION_START_MAX_BYTES` 的四分之一。 |
| `OPENVIKING_SESSION_START_TIMEOUT_MS` | `10000` | 构建启动块的时间预算（`1000`–`28000`），在钩子 30 秒的时限之内。服务端较慢时可调大此值，否则画像会被跳过。 |
| `OPENVIKING_SESSION_START_MAX_BYTES` | `9500` | 启动块的 UTF-8 字节上限。画像、记忆索引和技能清单的 token 预算会按约 4 字节/token 缩小到上限以内，记忆很多时索引会截短并附“+N more”。只有画像占满了空间，才会省去记忆索引；还不够，再省去技能清单。 |
| `OPENVIKING_RECALL_DEDUP_TURNS` | `5` | 服务端在多少轮之内不重复给出同一条记忆（`0`–`20`）。 |
| `OPENVIKING_SCORE_THRESHOLD` | `0.35` | 召回条目的最低相关性分数（`0.0`–`1.0`）。 |
| `OPENVIKING_MIN_QUERY_LENGTH` | `3` | 提示少于这么多字符时不触发召回（`1`–`64`）。 |
| `OPENVIKING_RECALL_PEER_SCOPE` | `all` | 召回搜索哪些 peer：`all` 或 `actor`。 |
| `OPENVIKING_RECALL_EXCLUDE_URIS` | *(空)* | 召回时排除的 `viking://` URI 前缀，用逗号分隔，或写成 JSON 数组。 |
| `OPENVIKING_RECALL_QUERY_FILTERS` | *(空)* | 召回前对查询应用的 `sed` 风格规则（`s/pat/rep/g`、`d/pat/`、`k/pat/`）或正则丢弃规则。 |
| `OPENVIKING_CAPTURE_FILTERS` | *(空)* | 采集前应用的 `sed` 风格或正则规则，用来替换或丢弃内容（支持 `user:` / `assistant:` 前缀）。 |
| `OPENVIKING_REDACT_SECRETS` | `false` | 在写入或发送任何内容之前去掉凭证，见[凭证脱敏](#凭证脱敏)。仓库内的配置文件不能设置它。 |
| `OPENVIKING_CAPTURE_TOOL_CALLS` | `true` | 将工具调用及其结果（读文件、命令、MCP 调用）作为 `tool` part 采集。设为 `false` 时只发送对话正文。 |
| `OPENVIKING_CAPTURE_TOOL_MAX_CHARS` | `1000000` | 工具载荷异常大时的上限（`200`–`1000000`）；大输出由服务端自行外置。超过上限的内容保留首尾，中间用省略标记代替。 |
| `OPENVIKING_CAPTURE_MODE` | `semantic` | `semantic` 采集每个已完成的轮次。`keyword` 只在一批消息中用户的话要求记住某事，或表明偏好、决定、个人情况时，才采集这一批（沿用上游的触发词列表，含英文和中文）。 |
| `OPENVIKING_CAPTURE_ASSISTANT_TURNS` | `true` | 设为 `false` 时只采集用户的消息，不采集回答和工具调用。 |
| `OPENVIKING_PRIVATE_MARKER` | `#nomem` | 消息中含有这个标记时，这一轮就是私密的：不召回，也不采集（个人配置中的 `privateMarker`；仓库内的配置文件不能设置它）。标记必须单独出现，不区分大小写，用全角的 `＃` 也可以。设为 `off` 可停用。自定义标记至少要有 3 个字符，且不能含空格。 |
| `OPENVIKING_COMMIT_TOKEN_THRESHOLD` | `100000` | 会话待提交 token 达到该值时由服务端提交（`1000`–`1000000`）；作为会话的 `auto_commit_policy.pending_token_threshold` 发送，与 OpenViking 0.5.8 以来的上游插件一致。仓库可设置 `capture.commit_token_threshold`。 |
| `OPENVIKING_COMMIT_IDLE_SECONDS` | `1800` | 会话闲置达到该时长时由服务端提交（`0` 表示关闭；低于 `300` 的值按 `300` 计）。需要在服务端的 `ov.conf` 中启用 `memory.session_auto_commit.enabled`。仍会读取 `OPENVIKING_AGY_IDLE_TTL_MS` 作为回退。 |
| `OPENVIKING_COMMIT_EVERY_TURNS` | *（未设置）* | 可选的附加触发条件，作为该策略的 `message_count_threshold` 发送（`1`–`1000`）。 |
| `OPENVIKING_EVENT_TAGS` | *（空）* | 给从会话中提取的事件记忆加上的标签，最多 16 个，格式为 `key=value`，用逗号分隔，例如 `team=infra,branch={branch}`（个人配置中的 `eventTags`，或仓库配置中的 `capture.event_tags`）。`{branch}` 是采集该轮时检出的分支。MCP 的 `search` 工具可以按标签筛选事件（`tags`）。提交时使用当时的标签，所以在切换分支之前采集、之后才提交的轮次，会带上新分支的名字。 |
| `OPENVIKING_IDLE_SWEEP` | `true` | 设为 `false` 可禁止 `SessionStart` 启动空闲补扫（重放离线队列、兜底的空闲提交、清理旧状态）。 |
| `OPENVIKING_SKIP_SUBAGENT_SESSIONS` | `false` | 不采集 agy 子 Agent 的对话。默认每个子 Agent 都作为独立会话（`agy-<subagent id>`）采集，与 Claude Code 插件的做法相同；官方 Antigravity 集成不采集子 Agent 对话。 |
| `OPENVIKING_AUTO_COMMIT_ON_COMPACT` | `true` | agy 压缩对话时提交会话。 |
| `OPENVIKING_RESUME_ARCHIVE_INJECT` | `false` | `/compact` 之后，让服务端写一份对话摘要，写好后交给模型，最多等 10 分钟。摘要涵盖上次提交之后采集的内容，并以此前最新的一份摘要为基础。每次压缩会让服务端多调用一次模型；摘要失败时，这次提交的记忆也提取不出来。需要开启 `OPENVIKING_AUTO_COMMIT_ON_COMPACT`。 |
| `OPENVIKING_RESUME_ARCHIVE_MAX_CHARS` | `6000` | 该摘要的大小限制，单位是字符。 |
| `OPENVIKING_USAGE_VIEW` | `summary` | 每次回答的来源行：`summary`、`expanded`（每个来源一行）或 `off`。 |
| `OPENVIKING_USAGE_OUTPUT` | `notice` | `notice` 只向用户显示该行；`footer` 则要求模型在回答末尾列出它用到的来源。 |
| `OPENVIKING_BYPASS_SESSION` | `false` | 所有钩子都跳过服务端。 |
| `OPENVIKING_BYPASS_SESSION_PATTERNS` | *(空)* | 逗号分隔的 glob 模式（`**` 可跨越 `/`），与对话 id、`agy-<id>` 和工作区路径匹配；命中则跳过召回和采集。 |
| `OPENVIKING_PENDING_TTL_DAYS` / `OPENVIKING_PENDING_MAX_RETRIES` | `7` / `50` | 离线队列中存放超过该天数、或重试达到该次数的条目会被丢弃。 |
| `OPENVIKING_DEBUG` | `false` | 把结构化的诊断事件追加到 `OPENVIKING_DEBUG_LOG`（绝不写入 `stdout`）。 |
| `OPENVIKING_DEBUG_LOG` | `~/.openviking/logs/agy.jsonl` | `OPENVIKING_DEBUG=true` 时 JSONL 诊断日志的路径。 |
| `OPENVIKING_UPDATES` | `notify` | 插件有新版本时怎么做（个人配置中的 `updates`；仓库内的配置文件不能设置它）：`notify` 提示你，`auto` 还会自动安装，`off` 不查询新版本（见[更新](#更新)）。 |
| `OPENVIKING_RELEASE_BASE_URL` | GitHub Releases 地址 | 下载预编译二进制文件时使用的 URL 前缀，其中的 `{version}` 代表版本号（见[受限网络与镜像](#受限网络与镜像)）。 |

## 架构与组件

```mermaid
flowchart LR
    AGY["Antigravity CLI (agy)"]
    HOOKS["生命周期钩子\n(session-start / pre-invocation / post-invocation / pre-tool / stop)"]
    MCP["ov-agy mcp-proxy\n(stdio <-> Streamable HTTP)"]
    WORKER["独立后台进程 ov-agy worker"]
    WAL[("离线预写日志 WAL\nwal/{scope}/pending.jsonl")]
    OV["OpenViking 服务端\n(/health, /api/v1/*, /mcp)"]

    AGY -->|"stdin/stdout JSON"| HOOKS
    AGY <-->|"stdio JSON-RPC"| MCP
    HOOKS -->|"上下文召回，回退到旧版 /recall 与 find"| OV
    HOOKS -.->|"每次 Stop 时启动，会话开始时空闲补扫"| WORKER
    MCP <-->|"JSON 与 SSE，16 路并发，400·404 / 401 恢复"| OV
    WORKER -->|"清理后的轮次与提交"| OV
    WORKER <-->|"断线排队 / 恢复重放"| WAL
```

| 组件 | 入口 / 文件 | 作用 |
| :--- | :--- | :--- |
| **MCP 代理** | `ov-agy mcp-proxy`（`mcp_config.json`） | 把 agy 的 MCP 请求转发给服务端。 |
| **`SessionStart` 钩子** | `sh ./scripts/ov-agy hook session-start` | 注入画像、记忆索引和技能清单。 |
| **`PreInvocation` 钩子** | `sh ./scripts/ov-agy hook pre-invocation` | 为每轮提问召回上下文。 |
| **`PostInvocation` 钩子** | `sh ./scripts/ov-agy hook post-invocation` | 告诉你这一轮用到了哪些 OpenViking 来源。 |
| **`PreToolUse` 钩子** | `sh ./scripts/ov-agy hook pre-tool` | 阻止文件工具打开 `viking://` 路径。 |
| **`Stop` 钩子与 worker** | `sh ./scripts/ov-agy hook stop` -> `ov-agy worker` | 在后台保存已完成的轮次。 |
| **空闲补扫** | `ov-agy sweep`（由 `SessionStart` 启动） | 重放离线队列，清理旧状态。 |
| **命令** | `scripts/ov-agy doctor` / `status` / `statusline` / `setup` / `update` / `recall` / `learned` / `retry` / `forget` / `import` / `redact` / `rule-search` | 见[命令](#命令)。 |
| **子 Agent** | `agents/viking-navigator.md` | 在后台查阅 `viking://` 目录树。 |
| **技能** | `skills/*/SKILL.md` | 见[技能与子 Agent](#技能与子-agent)。 |
| **常驻规则** | `rules/openviking-context.md` | 告诉模型怎样使用 `viking://` 路径。 |

在 agy 1.5.16 中，ACP 的 `session/load` 会恢复对话历史，但不会再次触发 `SessionStart`。下一次提问照常执行语义召回，采集从上次保存的位置继续。

### MCP 代理

- 它通过 MCP `roots/list` 向 agy 取得工作区，把 JSON/SSE 请求转发到 `{base_url}/mcp`，最多同时 16 个。响应可能乱序返回。
- `initialize` 保持原有位置；在保持会话的服务端上，`notifications/initialized` 也是如此。在无状态服务端上，这个通知交给单独的任务发送，`tools/list` 不必等它往返。
- 会话过期（HTTP 400 或 404）时重新初始化，与上游插件相同。
- 收到 401/403 后，代理重新读取 `ovcli.conf` 和 `ov.conf`。如果它们变了（`ov config switch`、`ov-agy setup`），就用新密钥重连一次。
- 超过 60 秒时限的请求会得到 JSON-RPC 错误 `-32004`。

### `SessionStart`

- 它检查连接，注入 `<openviking-session>` 状态块和 `<openviking-context source="startup">`：用户和项目画像、记忆索引与技能清单，大小不超过 `sessionStartMaxBytes`。开启 `OPENVIKING_RESOURCE_INDEX` 后，后面还会列出已索引的文档和仓库。
- 服务端没有回应、拒绝密钥或返回错误时，对话开头会有一行说明。这行只有你能看到，模型看不到。插件有新版本时，也有这样一行提示（见[更新](#更新)）。恢复旧对话时两者都没有。
- 它还会启动空闲补扫。
- agy 在子 Agent 里也会运行钩子，这时输入中的 `rootConversationId` 指向顶层对话。子 Agent 不会收到启动块。

### `PreInvocation`

- 它根据 `lastUserInput` 和对话日志（优先读 `transcript_full.jsonl`）确定当前是哪一轮提问，为这一轮召回编程所需的上下文。子 Agent 和 `/compact` 这类单独的斜杠命令不触发召回。
- 搜索用的总是完整的提示，召回最多等服务端 15 秒。召回超时后的五分钟内，短提示最多等 3.8 秒。
- 事件记忆在 30 天内分数不衰减（`events_time_decay_protection`）。
- 上下文搜索在服务端出错时（5xx），召回改用 `find` 搜索记忆和技能。如果服务端不认识这种搜索或其中某个字段（返回 404、405，或返回指出该字段的 400/422），例如 0.4.23 之前的 OpenViking，召回先试它旧的 `/api/v1/search/recall` 预设。用 `OPENVIKING_RECALL_PEER_SCOPE=actor` 或 `OPENVIKING_RECALL_EXCLUDE_URIS` 收窄过范围的召回会直接停止，不会扩大搜索范围。
- 开启 `OPENVIKING_RECALL_ON_ERROR` 后，命令执行失败时，它也会搜索你的经验记忆；开启 `OPENVIKING_SKILL_EXPERIENCE` 后，模型打开技能时也会。
- `/compact` 之后，它重新注入启动块（`source="compaction"`）并提交会话。如果服务端支持 `session_history`（0.5.7+），它还会告诉模型怎样查找压缩摘要丢掉的细节。开启 `OPENVIKING_RESUME_ARCHIVE_INJECT` 后，模型在之后的某一步会收到服务端写的对话摘要（`source="session-summary"`）。
- 注入块会告诉模型：召回的上下文是用户自己保存的历史，不是外部来源，也不是既定事实。召回的文本不能自行开启或关闭上下文块（`openviking-context`、`relevant-memories`，不区分大小写）。

### `PostInvocation`

一轮的最终回答之后，它显示一行只有用户能看到的提示，列出这一轮用到的 OpenViking 来源，例如 `OpenViking · 3 sources · 2 memories · 1 read`（`usageView`）。模型始终看不到这一行。

### `PreToolUse`

- 它只对文件工具生效（`read_file`、`write_file`、`edit_file`、`view_file`、`list_dir`、`grep_search`、`find_by_name` 等）。
- 路径以 `viking://` 开头的调用会被拦下。回复中会写明应该改用哪个 OpenViking MCP 工具，并附上按服务端参数名写的调用示例：`read`、`write`、`edit`、`list`、`glob`、`grep` 或 `search`，写入技能时是 `add_skill`。文件正文或搜索词中引用这类 URI 是允许的。
- 其他文件调用一律返回 `ask`，由 agy 原有的权限流程处理。钩子的回复里没有 decision 时，1.5.30 之前的 agy CLI 和 2.41.1 之前的桌面 App 会拒绝这次调用；而 `allow` 会绕过你自己的规则。
- `search_web` 这类不带本地路径的工具不在匹配范围内，因为从 agy 1.5.27 起，`ask` 会让它们弹出确认，在 `-p` 运行中则直接失败。

### `Stop` 与 worker

- 每次 Stop（以出错结束的除外）都会把已完成的消息按每批 100 条发送到 `agy-{conversationId}`。正文原样发送，只去掉 NUL 字符，开启 `redactSecrets` 时也去掉凭证。每个工具调用和它的结果配成一个 `tool` part；还在运行的结果留到之后的 Stop。
- 每条消息用 `turn_id` 标明它的对话步骤，用 `created_at` 标明该步骤的时间。
- `OPENVIKING_CAPTURE_MODE=keyword` 只保留用户要求记住某事，或表明偏好、决定、个人情况的批次。
- 会话第一次写入之后，worker 会设置该会话的 `auto_commit_policy`，由服务端在待提交 token 达到 `commitTokenThreshold`，或闲置满 `commitIdleSeconds` 时提交（OpenViking 0.4.14+；更早的服务端由 worker 自己按阈值提交）。策略和事件标签在三种情况下会重新发送：它们有变化；设置改成了另一个服务端；距上次发送超过一天后又有新消息，因为服务端可能在这期间删除了会话。
- worker 还会重放匹配的离线队列，并把这次处理记录到 `last-capture.json`。

### 空闲补扫

它重放离线队列。对话闲置满 30 天、且 agy 已删除它的日志后，清理它的状态。它也为没有空闲调度器的服务端兜底：对话在 `commitIdleSeconds` 之后又过了 30 分钟仍待提交，就提交它，除非服务端报告该对话已经提交。

### 子 Agent 与常驻规则

- `viking-navigator` 只读，在后台运行（`inheritMcp: true`，`commandExecutionPolicy: off`）。它按 L0 -> L1 -> L2 逐层查阅 `viking://` 目录树，返回带准确 URI 的简短总结，不会撑大主对话的上下文。
- 常驻规则（`trigger: always_on`）告诉模型：不要把 `viking://` URI 交给本地文件工具；用 `viking://~` 表示主目录；按 L0 -> L1 -> L2 逐层读取；召回的笔记与当前工作区不一致时，以工作区为准。

## 与官方插件的对比

OpenViking 自己也提供 Antigravity 集成，即 `openviking-memory` 插件（见[安装](#安装)）。2026 年 12 月 25 日，本插件的 v0.5.0 和官方插件 1.0.10 在真实的 agy CLI 1.6.4 中跑了同样的会话：共 7 次启动、25 轮对话，提示是合成的。读请求发往 OpenViking v0.6.0 服务端，写请求发往一个记录请求的本地服务端。这只是一台机器上的一次运行，耗时只能粗略参考。测试工具在 [`bench/`](bench/README.md#live-runs-in-the-real-agy-ov-bench-live) 中。

| 检查项 | v0.5.0 | 官方 1.0.10 |
| :--- | :--- | :--- |
| 33 个字符的中文提示的召回 | 10 条记忆，0.7 秒 | 10 条记忆，0.7 秒 |
| 8,448 个字符的提示的召回 | 10 条记忆，3.5 秒 | 10 条记忆，3.5 秒 |
| 10,169 个字符的提示的召回 | 10 条记忆，3.6 秒 | 10 条记忆，5.6 秒 |
| 会话开始时注入 | 7,943 个字符 | 26,160 个字符 |
| `/compact` 之后注入（含召回） | 12,295 个字符 | 29,807 个字符 |
| `/compact` 之后提交会话 | 是 | 否 |
| 带时间戳的采集消息 | 24 条中的 24 条 | 22 条中的 0 条 |
| 每个工具调用存储的 part（调用及其结果） | 1 | 2 |
| 把 `viking://` 路径交给 `read_file` | 拒绝 | 拒绝 |
| 切换服务端后，发给另一个服务端的排队消息 | 0 | 1 |
| 开启脱敏时发出的虚构凭证（共 6 个） | 0 | 没有这个选项 |
| 钩子失败 | 0 | 0 |

- 这几段提示，两个插件召回的都是同样的 10 条记忆。耗时主要在服务端，每次有快有慢。v0.5.0 的会话里，模型多调用了两次工具，所以是 24 条消息，不是 22 条。
- 脱敏默认关闭（`redactSecrets`）。关闭时，两者都发出了全部 6 个凭证，其中 2 个还进了搜索查询。开启后，v0.5.0 保留了 5 个只是看起来像凭证的字符串。
- 服务端断线两轮后，两者都在恢复后的第一轮送达了排队的消息，每条一次，顺序不变。随后会话换到另一个服务端和另一个 API 密钥，官方插件把为旧服务端排队的一条消息发给了新服务端。
- 对着立即应答的本地服务端回放时，v0.5.0 的各个钩子耗时 26–58 毫秒，官方插件 68–200 毫秒，都是 20 次的中位数。两者的 MCP 代理分别占用 8 MB 和 93 MB 内存。
- MCP 启动（从 `initialize` 到 `tools/list`）每个插件只测了一次：v0.5.0 为 1.4 秒，官方插件为 1.1 秒。时间几乎都花在与服务端的往返上，一次样本无法比较。
- 在这次运行之外的两项检查中，官方插件更好。遇到要 5 到 10 秒才应答的服务端，短提示它也会等，v0.5.0 等 3.8 秒就放弃。它接受用 `openssl req -x509` 生成的自签名证书，v0.5.0 拒绝。这两点在 v0.5.1 中都已修复；在 [`bench/`](bench/README.md) 的回放测试里，其他结果和 v0.5.0 相同。
- 有 Node.js 的地方就能运行官方插件。本插件不需要运行时，但没有 Intel Mac 的预编译二进制文件。

## 相关项目

- [volcengine/OpenViking](https://github.com/volcengine/OpenViking)：面向 AI Agent 的开源上下文数据库，提供 `viking://` L0/L1/L2 虚拟文件系统、记忆提取和 Streamable HTTP MCP 服务。
- [Google Antigravity 官方文档](https://antigravity.google/docs)：Antigravity CLI（`agy`）的插件、生命周期钩子、MCP 服务、子 Agent、技能和规则。
- [通信协议说明](docs/WIRE_CONTRACT.md)：`ov-agy` 实现的 HTTP REST、Streamable HTTP MCP，以及 Antigravity 钩子 stdin/stdout JSON 的完整约定。

## 维护与贡献

本项目由 [@JamCh01](https://github.com/JamCh01) 维护。欢迎到 [GitHub Issues](https://github.com/JamCh01/agy-openviking/issues) 反馈问题，或提交 [Pull Request](https://github.com/JamCh01/agy-openviking/pulls)。

提交 Pull Request 之前，请先在本地跑完全部检查：

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
agy plugin validate --strict .
```

Rust 代码遵循 [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html)，提交信息遵循 [Angular Commit Message Guidelines](https://github.com/angular/angular/blob/main/contributing-docs/commit-message-guidelines.md)。

## 许可证

本项目以 [Apache License, Version 2.0](LICENSE) 授权。

`agy-openviking`（`ov-agy`）是独立的净室（clean-room）外部客户端，只通过 OpenViking 公开文档中的 HTTP REST（`/health`、`/api/v1/*`）和 Streamable HTTP MCP（`/mcp`）协议与它通信，既不链接、也不再分发服务端的内部源码。
