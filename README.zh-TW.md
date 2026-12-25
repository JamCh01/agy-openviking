<div align="center">
  <img src="assets/logo.svg" alt="agy-openviking logo" width="96" height="96" />
  <h1>agy-openviking</h1>
  <p>以 Rust 撰寫的外掛，讓 Google Antigravity CLI（<code>agy</code>）用上 OpenViking 的長期記憶和分層的 <code>viking://</code> 脈絡檔案系統。不需要 Node.js。</p>

  <p>
    <a href="https://github.com/JamCh01/agy-openviking/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/JamCh01/agy-openviking/ci.yml?branch=main&label=CI&logo=github" alt="CI Status" /></a>
    <a href="https://github.com/JamCh01/agy-openviking/releases"><img src="https://img.shields.io/github/v/release/JamCh01/agy-openviking?logo=github" alt="GitHub Release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License: Apache-2.0" /></a>
    <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-2021_Edition-DEA584?logo=rust&logoColor=white" alt="Rust 2021 Edition" /></a>
  </p>

  <p>
    <a href="README.md">English</a> | <a href="README.zh-CN.md">简体中文</a> | <strong>繁體中文</strong> | <a href="README.ja.md">日本語</a>
  </p>
</div>

---

## 目錄

- [背景](#背景)
- [安裝](#安裝)
- [使用與設定](#使用與設定)
- [架構與元件](#架構與元件)
- [與官方外掛的比較](#與官方外掛的比較)
- [相關專案](#相關專案)
- [維護與貢獻](#維護與貢獻)
- [授權條款](#授權條款)

## 背景

[OpenViking](https://github.com/volcengine/OpenViking) 把 AI 代理人的長期記憶、團隊文件、可重複使用的技能和編譯後的架構規範放在同一個虛擬檔案系統 `viking://` 裡。內容分層存放，代理人可以由淺入深地讀：**L0（摘要）-> L1（概覽）-> L2（全文）**。

`agy-openviking`（`ov-agy`）用上了 agy 的全部五種擴充方式，把 OpenViking 接入 Google Antigravity CLI（`agy`）：**MCP 伺服器、生命週期掛鉤、子代理、技能和規則**。它是單一的 Rust 原生執行檔，**執行時不需要 Node.js，也不需要 Python**。

- **不妨礙 agy。** `PreToolUse` 在每次檔案操作之前執行，`Stop` 在每輪結束時執行。這兩個掛鉤同步執行，不啟動非同步執行環境，自身耗時 `< 1 ms`。所有掛鉤都會攔截網路逾時和設定錯誤，以結束代碼 `0` 回傳安全的備援 JSON，因此 OpenViking 離線時 `agy` 照常運作。
- **每輪提問只檢索一次。** 一輪中的第一次模型呼叫依目前的提問和對話步驟檢索。工具迴圈（`invocationNum > 0`）和模型回覆後的喚醒都會跳過檢索。
- **同一個儲存庫，簽出到哪裡都算同一個。** 連結的 Git worktree 會順著 `gitdir:` 和 `commondir` 找到共用的 `.git/config`；SSH（`git@github.com:Org/Repo.git`）和 HTTPS（`https://github.com/Org/Repo.git`）兩種遠端網址會得到相同的儲存庫 `peer` 識別碼。
- **不會把檢索到的記憶當成新記憶再存一次。** 獨立的背景 worker 在儲存一輪對話之前，會先去除注入的 `<openviking-context>`、`<openviking-session>` 和 `<available-skills>` 區塊。
- **伺服器斷線時，訊息先排隊。** 尚未送出的訊息會寫入 JSONL 格式的預寫式日誌 `wal/<scope>/pending.jsonl`（以 `fs4` 鎖定，上限 `10 MiB`），伺服器恢復後再送出。

## 安裝

### 前置條件

1. macOS 或 Linux 上的 **Google Antigravity CLI（`agy`）**。Intel Mac 沒有預先編譯的執行檔，需要[從原始碼建置](#從原始碼建置本機開發)。Windows 尚未測試：掛鉤和 MCP 伺服器都以 `sh ./scripts/ov-agy` 啟動，因此 Git for Windows 內附的 `sh` 必須在 `PATH` 中（安裝時請選擇「Use Git and optional Unix tools from the Command Prompt」）。
2. **OpenViking 伺服器**，在本機執行（`http://127.0.0.1:1933`），或可透過 HTTPS 連線。
   - **閒置提交**：agy 沒有工作階段結束事件，閒置的對話要靠伺服器提交。這需要 OpenViking 0.4.14 或更新版本，並在其 `ov.conf` 中設定 `"memory": {"session_auto_commit": {"enabled": true}}`。
   - **TLS**：`ov-agy` 使用 rustls，信任內建的 Mozilla 根憑證和作業系統的憑證存放區（macOS 鑰匙圈、Linux CA 憑證包、Windows 憑證存放區；設定 `SSL_CERT_FILE` / `SSL_CERT_DIR` 後，會以其取代系統憑證存放區）。私有 CA 不在憑證存放區時，請將 `OPENVIKING_CA_CERTS` 指向其 PEM 檔案。伺服器使用自簽憑證時，請指向該憑證，其 `subjectAltName` 必須包含伺服器的主機名稱。憑證遭拒時，`ov-agy doctor` 會說明原因。

### 一行指令遠端安裝

```bash
agy plugin install https://github.com/JamCh01/agy-openviking
```

agy 的 `/plugin` 市集只列出 Google 精選的目錄，因此本外掛要從 GitHub 儲存庫安裝，也可以從本機目錄安裝（見下文）。

> [!NOTE]
> OpenViking 官方也提供 Antigravity 整合，即 `openviking-memory` 外掛（`curl -fsSL https://openviking.ai/install | bash -s -- --harness antigravity`）。兩個外掛只裝一個。若兩個都裝，每一輪都會檢索和擷取兩次，分別寫入 `agy-…` 和 `ag-…` 工作階段，agy 也會把每個 OpenViking 工具列出兩次。`ov-agy doctor` 會回報第二個整合，包括你自己寫在 `~/.gemini/config/mcp_config.json` 裡的 OpenViking 伺服器。
>
> - 移除官方外掛：`curl -fsSL https://openviking.ai/install | bash -s -- --uninstall --yes --harness antigravity`
> - 移除本外掛：`agy plugin uninstall openviking`

如果沒有本機編譯的版本，`./scripts/ov-agy` 第一次啟動時會下載預先編譯的執行檔：

1. 從 `.antigravity-plugin/plugin.json` 讀取外掛的 `version`。
2. 將對應版本和平台的壓縮檔（`aarch64-apple-darwin`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl` 或 `x86_64-pc-windows-msvc`）下載到獨立的暫存目錄。
3. 以 `checksums.txt` 驗證壓縮檔的 **SHA-256**。
4. 以原子重新命名（`mv -f`）將執行檔放到 `${PLUGIN_DATA}/bin/ov-agy-v<version>`，這樣 `mcp-proxy` 和 `SessionStart` 同時啟動也不會衝突。

MCP 伺服器會等下載完成，掛鉤不等，因為舊版 agy（CLI 早於 1.5.25，桌面 App 早於 2.39.0）在 `PreToolUse` 掛鉤逾時後會判定工具呼叫失敗。執行檔快取好之前，每個掛鉤都立即回覆（`PreToolUse` 回傳 `ask`，其餘回傳 `{}`），並只在背景啟動一次下載。

### 更新

agy 不會更新外掛，因此新對話開始時，`ov-agy` 會在背景向 GitHub 查詢最新版本：每天最多一次，查詢失敗時每小時最多一次。有新版本時，對話開頭會有一行提示，每天最多一次。這行只有你看得到，模型看不到。`ov-agy status`、`ov-agy doctor` 和狀態列也會顯示新版本。安裝新版本：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy update
```

這個指令先下載新的執行檔，驗證 SHA-256 並試執行，再讓 agy 安裝這個版本。agy 會取代整個外掛目錄，所以如果你在裡面改過或新增過內容，指令會停下來。任何一步失敗，原來的版本都會保留。已經開啟的對話，可能要到結束才會換用新的 MCP 伺服器。加上 `--check`，指令只顯示最新版本是哪個。

平時自動做什麼，由個人設定中的 `updates` 或環境變數 `OPENVIKING_UPDATES` 決定：

- `notify`（預設）：提示有新版本。
- `auto`：還會在背景安裝，並在下一個對話開頭告訴你。這樣，新版本的程式碼在你看過之前就會在你的機器上執行。主版本號變更時只提示，不自動安裝。
- `off`：不查詢新版本。`ov-agy update` 仍然可用。

儲存庫內的設定檔不能設定它。查詢時只告訴 GitHub 你目前的版本。從原始碼建置的外掛不會查詢，`update` 也不會取代它。0.4.1 及更早的版本不能自行更新，請重新執行一次上面的安裝指令。要退回舊版本，就指定它的標籤，例如 `agy plugin install https://github.com/JamCh01/agy-openviking/tree/v0.4.1`。如果用的是 `auto`，先改掉這個設定，否則又會更新到最新版本。

### 受限網路與鏡像

在中國大陸、企業內網或隔離網路中，請將 `OPENVIKING_RELEASE_BASE_URL` 設為 GitHub Release 檔案的鏡像或代理網址，其中的 `{version}` 代表版本號。該處必須有 `ov-agy-v<version>-<target>.tar.gz` / `.zip` 和 `checksums.txt`：

```bash
export OPENVIKING_RELEASE_BASE_URL="https://mirror.example.com/JamCh01/agy-openviking/releases/download/v{version}"
```

如果網址裡寫的是固定版本，`ov-agy` 就找不到新版本的檔案，也不會提示更新。查詢新版本和 agy 的安裝仍需連線到 github.com。

### 從原始碼建置（本機開發）

需要穩定版 Rust 工具鏈（`cargo`，Rust 2021 edition）：

```bash
git clone https://github.com/JamCh01/agy-openviking.git
cd agy-openviking
cargo build --release
agy plugin validate --strict .
agy plugin install .
```

外掛目錄裡有 `target/release/ov-agy`（或 `target/debug/ov-agy`）時，`./scripts/ov-agy` 會直接執行它，不下載任何東西。

## 使用與設定

### 快速設定（`~/.openviking/ovcli.conf`）

外掛的 setup 指令會詢問網址和金鑰，向伺服器驗證（可連線、金鑰有效、不是 root key），再合併寫入 `~/.openviking/ovcli.conf`。原本的檔案保留為 `ovcli.conf.bak-<time>`，兩個檔案的權限都是 0600：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy setup
# without prompts, keeping the key out of shell history:
printf '%s\n' "$OV_KEY" | ~/.gemini/config/plugins/openviking/scripts/ov-agy setup --url https://ov.example.com --api-key-stdin --yes
```

`--dry-run` 顯示合併後的檔案，其中的金鑰已遮蔽；`--no-verify` 略過伺服器檢查。OpenViking CLI 的 `ov config` 寫入的是同一個檔案。若要手動撰寫，請建立 `~/.openviking/ovcli.conf`（`chmod 600`）：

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
> **不要把 `server.root_api_key` 用於 `/mcp`。** OpenViking 只允許用這把金鑰（寫在 `ov.conf` 中）做叢集管理，用它存取 `/mcp` 和租戶記憶端點會被拒絕，回傳 `403 Forbidden`。請用 `ov config` 設定 **User**（或租戶 **Admin**）API 金鑰，或連線到 `127.0.0.1:1933` 上免驗證的本機 OpenViking。

### 指令

| 指令 | 作用 |
| :--- | :--- |
| `ov-agy doctor` | 檢查安裝、設定、伺服器和近期活動，並提供每個問題的修正方式。同一個 agy 裡還有第二個 OpenViking 整合時，也會提示。 |
| `ov-agy status` | 用一個畫面顯示外掛目前在做什麼。 |
| `ov-agy statusline` | 輸出一行文字，供 agy 的狀態列顯示（見下文）。 |
| `ov-agy setup` | 將驗證過的網址和金鑰寫入 `ovcli.conf`（見上文）。 |
| `ov-agy update` | 安裝外掛的最新版本。加上 `--check` 只顯示最新版本是哪個（見[更新](#更新)）。 |
| `ov-agy recall [問題]` | 依自動檢索的方式搜尋一次，並說明結果（見[檢查檢索與萃取](#檢查檢索與萃取)）。 |
| `ov-agy learned [id]` | 顯示一個對話的每次提交新增、修改、刪除了哪些記憶（見[檢查檢索與萃取](#檢查檢索與萃取)）。 |
| `ov-agy retry [id]` | 列出沒能萃取出記憶的提交；加上 `--yes` 就讓伺服器重新萃取。 |
| `ov-agy forget [id]` | 顯示 OpenViking 儲存了一個對話的哪些內容；加上 `--yes` 就刪除它們（見[刪除已儲存的對話](#刪除已儲存的對話)）。 |
| `ov-agy import [id]` | 列出外掛從未擷取過的 agy 對話；加上 `--yes` 就將它們送到 OpenViking（見[匯入舊對話](#匯入舊對話)）。 |
| `ov-agy redact <檔案>` | 輸出一段文字經過憑證遮罩後的樣子。 |
| `ov-agy rule-search` | 列出適用於某個任務的團隊規範（編譯後的），供 `/ov-rule-search` 技能使用。 |

在終端機裡執行時，請寫啟動器的完整路徑：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy doctor
~/.gemini/config/plugins/openviking/scripts/ov-agy doctor --json
~/.gemini/config/plugins/openviking/scripts/ov-agy status
~/.gemini/config/plugins/openviking/scripts/ov-agy status --host desktop
```

agy 的 CLI、桌面 App 和 IDE 各有一份外掛資料。`doctor` 和 `status` 預設讀取最近使用的那一份；在對話中執行時，讀取保存該對話的那一份。用 `--host cli`、`desktop`、`ide` 或 `all` 可以指定；外掛沒有在該產品中執行過時，結束代碼是 2。

`doctor` 的檢查結果標示為 ok/info/warn/fail，分為五個部分：

- **外掛安裝**：manifest、最近一次更新查詢、掛鉤、啟動器、MCP 項目、是否在 agy 中啟用、其他 OpenViking 整合。
- **設定**：來源、網址格式檢查、遮蔽後的金鑰、root key 誤用檢查、peer、開關、代理伺服器變數、TLS 根憑證。
- **伺服器**：`/health` 以及金鑰對應的身分、`/ready`、`/api/v1/system/status`、試讀 `viking://~/memories`、MCP `tools/list`。如果伺服器就在本機，還會檢查 `ov.conf` 中只有外掛才讀取的設定和讓閒置提交維持停用的設定，以及它的連接埠上有沒有程式在監聽。
- **記憶萃取**：最近 7 天的提交中，萃取成功、失敗和仍在進行的各有多少，以及失敗的原因。
- **近期活動**：最近一次注入、檢索以及提供結果的路徑、擷取、離線佇列、除錯日誌中的掛鉤錯誤。

有檢查失敗時，文字報告的結束代碼是 1。`--json` 的結束代碼是 0，並帶有 `ok` 欄位。

`statusline` 用於 agy CLI 的狀態列。它輸出一行文字，例如 `OpenViking capturing · recall 4 memories, 0.8 s`：目前的對話是否正在擷取、最近一次檢索找到什麼、離線佇列中有多少筆等待送出，以及外掛有沒有可以安裝的新版本。它只讀取本機檔案。若要啟用，將以下內容加入 `~/.gemini/antigravity-cli/settings.json`：

```json
{
  "statusLine": {
    "type": "command",
    "command": "sh ~/.gemini/config/plugins/openviking/scripts/ov-agy statusline",
    "stack_with_default": true
  }
}
```

### 檢查檢索與萃取

`ov-agy recall "<問題>"` 以目前目錄的設定搜尋一次，方式與你在 agy 裡送出這段文字時的自動檢索相同。它會輸出實際送出的查詢、每筆結果的分數和來源（本專案、其他專案或共用）、捨棄了什麼，以及花費的時間。如果自動檢索不會為這則訊息搜尋，它會說明原因。加上 `--show`，還會輸出 agy 會收到的文字。檢索關閉時也可以用這個指令。這次搜尋不屬於任何對話：不在伺服器留下工作階段，也不寫入本機檔案，對話中已經提供過的記憶也不會被排除。

每次提交之後，OpenViking 會在背景從新訊息中萃取記憶。`ov-agy learned <id>` 按提交列出一個對話新增、修改、刪除了哪些記憶；加上 `--diff` 還會顯示變更的行。不寫 id 時，它取正在進行的對話；沒有的話，就列出最近的對話。

萃取可能失敗，例如伺服器使用的語言模型達到了限額。伺服器不會自己重做，之後的提交也只處理它自己的訊息。`ov-agy doctor` 統計最近 7 天的失敗次數，`ov-agy retry` 列出這些提交和失敗的原因（`--days N` 可以往前多查幾天）。如果原因是模型的輸出上限，兩個指令都會寫出要改的伺服器設定。加上 `--yes`，伺服器就重新萃取它們，從最早失敗的開始，一次一個（需要 OpenViking 0.5.4 以上）。每個提交要呼叫幾次模型，花幾分鐘；`--limit N` 表示做完 N 個就停。遇到下一個提交同樣會碰到的錯誤，例如限流、額度用完或金鑰被拒絕，指令也會停下；連續失敗兩次同樣停下。

OpenViking 0.6.0 起可以刪除若干天沒有使用的工作階段，但只在有人提出請求時才刪（`ov task emit --task-type directory_expire`），不會自己刪。刪除之後，`learned` 和 `forget` 會說明工作階段已經不在了，以及可能的原因；`retry` 找不到它的提交，`forget --memories` 也無法再判斷哪些記憶來自它。對話繼續時，外掛會重新建立工作階段。

### 匯入舊對話

`ov-agy import` 處理外掛從未擷取過的 agy 對話，例如安裝外掛之前的那些：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy import         # 列出可以匯入的對話，不送出任何內容
~/.gemini/config/plugins/openviking/scripts/ov-agy import --yes   # 將最早的 5 個送到 OpenViking
```

`--limit N` 改變數量，`--folder DIR` 只處理在這個目錄及其子目錄中進行的對話，`import <id> --yes` 只匯入你指定的對話。每送出一個對話，指令都會等 OpenViking 萃取完它的記憶，再送出下一個。每次萃取要呼叫幾次模型，花幾分鐘；萃取失敗時，指令停下的條件與 `ov-agy retry` 相同。之後你在匯入過的對話裡繼續工作，新的內容照常擷取。

匯入使用你目前的設定，與平時的擷取一樣：私密輪次不會送出，關閉擷取的目錄會略過，啟用 `redactSecrets` 時會先去除憑證。含 `{branch}` 的事件標籤不會加上，因為當時所在的分支已經無從得知。以下對話不會匯入：所在目錄已經不存在的（無法判斷屬於哪個專案）、子代理的、最近 30 分鐘內有變化的，以及 OpenViking 已經有的。清單會寫明每種各有多少個。

### 技能與子代理

- **`/ov-doctor`**：執行 `ov-agy doctor`，檢查外掛的狀態和設定。
- **`openviking-memory` 與 `openviking-skills`**：由模型自行呼叫，與 Codex 和 Claude Code 外掛相同。前者說明如何在脈絡搜尋、`find`、列表搜尋和 `grep` 之間選擇，如何讀取 `viking://` URI，什麼時候該寫入、什麼時候不該，以及記憶存放在哪裡。後者說明如何尋找、使用、建立、分享和遷移存放在 OpenViking 中的技能。
- **`/ov-ingest`**：將網頁文件、本機規格或 Git 儲存庫匯入 `viking://resources/...`（`add_resource`），或將可重複使用的技能打包匯入（`add_skill`），並追蹤非同步的 L0/L1 索引工作，直到完成。
- **`/ov-experience`**：排查故障時使用。它用 `find` 或 `search` 搜尋 `viking://~/memories/experiences`，再用 `read` 讀取最多三筆相符經驗的全文，標準 `viking://` URI 原樣傳遞。
- **`/ov-rule-search`**：在修改不熟悉的模組、公開介面或安全邊界之前使用。它執行 `ov-agy rule-search`，以外掛自己的憑證將任務送到 `POST /api/v1/rules/search`，列出適用的團隊約束（`applies_when` / `exception` 條件）。如果傳回結果不完整，技能會先讀取遺漏的規範，再開始行動。OpenViking 0.5.10 移除了技能先前使用的 MCP `rule_search` 工具；這個端點比 0.5.10 更早，輸入與該工具相同。
- **`/ov-forget`**：從 OpenViking 中刪除一個對話。它先列出 `ov-agy forget` 會刪除什麼，問你要不要連記憶一起刪，你回答之後才刪除。
- **`viking-navigator` 子代理**：需要大範圍查閱 `viking://resources` 或 `viking://~/memories` 時，可以請 `agy` 委派給它。它先看 L0 `.abstract.md` 和 L1 `.overview.md` 摘要來篩選，再有選擇地讀取 L2 原文。

### 不想存入記憶的內容

預設情況下，每個完成的輪次都會被擷取。有內容不想存入記憶時：

- **一則訊息和它的回答**：在訊息中的任意位置寫上 `#nomem`。這一輪不會檢索，也不會儲存任何內容，包括這則訊息、回答、工具呼叫，以及這一輪中啟動的子代理。回答之後會顯示一行確認。下一則訊息照常擷取，即使送出時 agy 仍在處理那則私密訊息。agy 自己的脈絡裡仍留著這一輪，因此之後的回答有可能重複其中的內容。
- **整個專案**：在 `<repo>/.openviking/config.local.json` 中寫入 `{"capture": {"enabled": false}}`。只想對某一次啟動的 agy 生效時，設定 `OPENVIKING_BYPASS_SESSION=1`。
- **只去除密碼和金鑰**：啟用[憑證遮罩](#憑證遮罩)。

### 刪除已儲存的對話

`ov-agy forget` 刪除 OpenViking 儲存的某個對話。在 agy 裡用 `/ov-forget`，在終端機裡直接執行指令：

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy forget        # 列出最近的對話
~/.gemini/config/plugins/openviking/scripts/ov-agy forget <id>   # 查看儲存了一個對話的哪些內容
```

這兩個指令都不會更動任何東西。第二個會在結尾列出用來刪除的指令：

- `forget <id> --yes`：刪除這個對話的工作階段、它的子代理工作階段，以及它們在離線佇列中的輪次。此後這台電腦上的所有 agy 產品都不再擷取這個對話。
- `forget <id> --yes --memories`：同時刪除這個對話建立的記憶。要不要刪記憶，得先決定：工作階段刪除之後，就查不到有哪些記憶了。

可能含有其他對話內容的記憶會保留，並在輸出中列出；你仍可以請 agy 逐筆刪除。如果 OpenViking 在處理這個對話時精簡、合併或刪除過任何記憶，這個對話建立的記憶就全部保留。模型用 MCP `remember` 工具存入的內容也會保留。後來的對話如果只是重複了某個事實，不會在那筆記憶裡留下痕跡，所以那筆記憶照樣會被刪除。

刪除後無法復原。agy 自己保存的對話仍留在你的電腦上。某個步驟失敗時，指令會說明還剩下什麼，結束代碼是 1；再執行一次即可完成。

### 憑證遮罩

預設關閉。以 `OPENVIKING_REDACT_SECRETS=true` 或個人設定中的 `redactSecrets` 啟用；儲存庫內的設定檔不能設定它。啟用後，擷取的訊息、工具呼叫及其結果、離線佇列（包括先前已排入的項目）、檢索查詢和規範檢索，都會在寫入或送出之前去除這些憑證：

- 命令列中的密碼（`-p`、`--password`、`sshpass`、`mysql -p…`、`curl -u`、`openssl pass:`）；
- 在密碼提示下輸入的內容，包括你在訊息裡告訴模型、由它輸入的密碼；
- 機密的環境變數和設定指派，以及 `user:pass@host`；
- `Authorization`、Bearer 和 API 金鑰標頭；
- 已知格式的權杖（GitHub、GitLab、Slack、OpenAI 和 Anthropic、AWS、Google、Stripe、npm、PyPI、Hugging Face、JWT）；
- 私密金鑰區塊；
- 「password is …」和簡體的「密码是 …」這類陳述；
- 已設定的 OpenViking 金鑰，以及機密的額外標頭。

辨識出的值，在沒有任何標記表明它是機密的地方也會去除：同一批次的其他位置、之後的訊息，以及這個對話的子代理。太短的值和一般單字除外，因為正常文字裡也會有它們。為此 `ov-agy` 最多讀取對話最近的 2 MiB；在那之前出現的密碼，只在符合上面某條規則的地方去除。

程式碼、`$DB_PASSWORD` 或 `<password>` 這類預留位置、雜湊值、ID 和測試輸出維持原樣。

想知道它會如何處理一段文字，執行 `ov-agy redact <檔案>`（`-` 表示讀取標準輸入）。它會輸出遮罩後的文字，並在標準錯誤輸出中列出每一類替換了幾處。無論遮罩是否啟用都能使用。

### 設定優先順序

`OPENVIKING_CREDENTIAL_SOURCE=auto`（預設）時，`ov-agy` 依下列順序決定各項設定，越前面優先順序越高：

1. **程序環境變數**（`OPENVIKING_*`）
2. **工作區本機覆寫**：`<repo>/.openviking/config.local.json`
3. **工作區共用設定**：`<repo>/.openviking/config.json`
4. **OpenViking CLI 設定**：`~/.openviking/ovcli.conf`（或 `OPENVIKING_CLI_CONFIG_FILE`），包括 `plugin.antigravity.*` 和 `plugin.*`
5. **OpenViking 伺服器設定**：`~/.openviking/ov.conf`（或 `OPENVIKING_CONFIG_FILE`），包括 `server.*` 和 `antigravity.*`
6. **內建預設值**：`http://127.0.0.1:1933`。如果兩個設定檔都不存在，也沒有設定 `OPENVIKING_MEMORY_ENABLED`，外掛就維持靜默停用，沒有額外負擔。

儲存庫裡的 `.openviking/config.json` 和 `.openviking/config.local.json` 任何人都能提交，因此這兩個檔案只能設定 `peer.{id,source}`、`recall.{enabled,peer_scope,dedup_turns,max_items,score_threshold}`、`capture.{enabled,commit_token_threshold,event_tags}`、`bypass.session_patterns` 和 `usage.{view,output}`。`~/.openviking/workspaces/` 中的個人登錄項目可以設定相同的鍵；對它所指的儲存庫，它的優先順序高於這兩個檔案。

過濾規則、除錯日誌、逾時等其他行為只從個人設定或環境變數讀取，伺服器網址、API 金鑰、帳號和使用者也是如此。`ov-agy doctor` 會列出每個被忽略的鍵。離線佇列依這些連線資訊和 peer 分開存放。舊版的 `wal/pending.jsonl` 會保留，供手動復原。

### 環境變數

| 環境變數 | 預設值 | 說明 |
| :--- | :--- | :--- |
| `OPENVIKING_MEMORY_ENABLED` | 自動（看有沒有設定檔） | 外掛總開關（`1`/`true`/`yes`/`on` 啟用，`0`/`false`/`no`/`off` 停用）。 |
| `OPENVIKING_CREDENTIAL_SOURCE` | `auto` | 憑證從哪裡讀取：`auto`、`cli`（僅設定檔）或 `env`（僅環境變數）。 |
| `OPENVIKING_URL` / `OPENVIKING_BASE_URL` | `http://127.0.0.1:1933` | OpenViking HTTP 伺服器基礎網址。 |
| `OPENVIKING_MCP_URL` | `{base_url}/mcp` | 覆寫 Streamable HTTP MCP 端點網址。 |
| `OPENVIKING_API_KEY` / `OPENVIKING_BEARER_TOKEN` | *(空)* | User 或租戶 Admin 的 API 金鑰，以 `Authorization: Bearer` 送出。 |
| `OPENVIKING_ACCOUNT` | *(空)* | trusted 模式使用的帳號，以 `X-OpenViking-Account` 標頭送出。 |
| `OPENVIKING_USER` | *(空)* | trusted 模式使用的使用者，以 `X-OpenViking-User` 標頭送出。 |
| `OPENVIKING_AUTH_MODE` | `api_key`；設定帳號或使用者時為 `trusted` | `trusted` 會送出帳號與使用者標頭；`api_key` 則僅由金鑰本身帶出身分。 |
| `OPENVIKING_EXTRA_HEADERS` | *(空)* | 額外請求標頭的 JSON 物件，供置於伺服器前方的閘道使用（例如 Cloudflare Access）。`Authorization`、`X-API-Key`、`Accept`、`Content-Type` 與 MCP 標頭不可被覆寫。 |
| `OPENVIKING_CA_CERTS` | *(空)* | 額外信任的憑證（PEM 憑證包），疊加在內建 Mozilla 根憑證與系統憑證存放區之上：私有 CA 的憑證，或伺服器自己的自簽憑證。也可在 `ovcli.conf` 的 `plugin.antigravity` 區塊設定 `caCerts`；未設定時回退到 Node 版 OpenViking 外掛讀取的 `NODE_EXTRA_CA_CERTS`。儲存庫內的設定檔不能設定它。 |
| `OPENVIKING_PEER_ID` | 自動（Git 遠端網址或目錄名） | 直接指定儲存庫的 peer 識別碼（`X-OpenViking-Actor-Peer`）。 |
| `OPENVIKING_PEER_SOURCE` | `git` | 未設定 peer 時的推導方式：`git`（`origin` 遠端，否則為儲存庫根目錄）、`cwd`、`none`，或含有 `{git_remote}`、`{git_root}`、`{cwd}`、`{dir}` 與 `{harness}` 的範本。 |
| `OPENVIKING_HOME` | `~/.openviking` | OpenViking 設定和日誌的根目錄。 |
| `OPENVIKING_CLI_CONFIG_FILE` | `~/.openviking/ovcli.conf` | OpenViking CLI 設定檔（JSON）的路徑。 |
| `OPENVIKING_CONFIG_FILE` | `~/.openviking/ov.conf` | OpenViking 伺服器設定檔（JSON）的路徑。 |
| `OPENVIKING_PLUGIN_DATA` / `OPENVIKING_STATE_DIR` | `~/.openviking/agy-plugin` | 存放工作階段狀態、檔案鎖、離線佇列 `wal/<scope>/pending.jsonl` 和已快取執行檔的目錄。 |
| `OPENVIKING_TIMEOUT_MS` | `15000` | HTTP 請求逾時，單位毫秒（`500`–`300000`）。 |
| `OPENVIKING_AUTO_RECALL` | `true` | 在 `PreInvocation` 中為每輪提問自動檢索脈絡。 |
| `OPENVIKING_AUTO_CAPTURE` | `true` | 在 `Stop` 時於背景擷取對話，並在 `SessionStart` 時執行閒置補掃。 |
| `OPENVIKING_RECALL_LIMIT` | 伺服器預設 | 明確設定的值（1–50）會依權重分配給六類程式開發來源，每類至少一項。舊版 `find` 預設取 6 項。 |
| `OPENVIKING_RECALL_MAX_TOKENS` | 伺服器預設 | 脈絡檢索的 token 預算（64–32000）。以每個 token 4 個字元換算（未設定時以 1600 token 計），也限制回退到 `/recall` 與 `find` 時注入的長度。 |
| `OPENVIKING_RECALL_COMPRESS` / `OPENVIKING_RECALL_REWRITE` | 關閉 | 設為 `server` 或 `auto` 啟用伺服器端改寫（設定鍵為上游使用的 `recallCompress`，或舊名 `recallRewrite`；agy 沒有本機壓縮器，因此 `client` 不會啟用改寫）。改寫一律使用長提示的檢索時限。 |
| `OPENVIKING_RECALL_COMPRESS_MAX_BULLETS` | 伺服器預設 | 改寫的要點數上限（`1`–`20`），僅在啟用改寫時以 `rewrite_max_bullets` 送出。 |
| `OPENVIKING_RECALL_TIMEOUT_MS` | *（未設定）* | `PreInvocation` 中短提示最多等待檢索多久（`1000`–`25000`）。未設定時與長提示一樣久，伺服器較慢時也等得到結果。檢索逾時後的五分鐘內是 3.8 秒，伺服器一有回應就恢復，因此卡住的伺服器不會拖住每個提示。 |
| `OPENVIKING_RECALL_LONG_TIMEOUT_MS` | `15000` | 長提示的檢索時限（`1000`–`25000`，不低於已設定的短提示時限）。伺服器經常超過此時間時，可以調大。短提示的時限較短時，時限從 500 字元時的短時限線性增加到 4000 字元時的此值；一個 CJK 字元以三個字元計。伺服器需要這些時間：在正式環境的伺服器上，4000 字元以上的提示需要 4–7 秒，曾有一次達 9.4 秒。提示一律整段搜尋，因為每次測試中，截短後的查詢檢索到的記憶都不同。 |
| `OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS` | *（未設定）* | 所有提示共用的固定時限（上游名稱為 `recallContextTimeoutMs`；`1000`–`25000`，`0` 表示沿用上述規則）。任何時限都會在掛鉤 27 秒的預算耗盡前 1 秒截止。 |
| `OPENVIKING_RECALL_EVENTS_DECAY_PROTECTION` | `30d` | 事件記憶在最後一次更新後的此時長內維持完整分數，之後才開始衰減（`off`，或 `7d`、`12h` 等時長）。 |
| `OPENVIKING_RECALL_QUERY_EXPANSION` | `off` | `auto` 或 `off`。伺服器的查詢擴展會讓每次檢索變慢，因此除非你指定模式，或把 `OPENVIKING_RECALL_TIMEOUT_MS` 設為 10 秒以上，檢索都會送出 `off`。啟用擴展時，檢索會多等 5 秒，這是伺服器為這一步設定的上限。 |
| `OPENVIKING_RECALL_ON_ERROR` | `false` | 實驗性功能（個人設定中的 `recallOnError`；儲存庫內的設定檔不能設定它）。模型執行的指令以非零碼結束並輸出錯誤訊息時，`ov-agy` 會在模型進行下一步之前，以這條指令和其中的錯誤行搜尋你的經驗記憶，把提到相同詞語的最多 3 筆提供給模型。每個對話最多搜尋 5 次，同一個錯誤只搜尋一次，每次最多等 2 秒；子代理、私密輪次，以及關閉自動檢索時都不搜尋。指令與其中的錯誤行會送到你的 OpenViking 伺服器；啟用 `redactSecrets` 時會先去除憑證。 |
| `OPENVIKING_SKILL_EXPERIENCE` | `false` | 實驗性功能（個人設定中的 `skillExperience`；儲存庫內的設定檔不能設定它）。模型開啟某個技能的 `SKILL.md` 時，`ov-agy` 會在模型進行下一步之前，為這個技能搜尋你的經驗記憶，把提到這個技能、或與其名稱和描述有兩個相同特徵詞的最多 3 筆提供給模型。每個對話最多搜尋 5 次，同一個技能只搜尋一次，每次最多等 2 秒；子代理、私密輪次，以及關閉自動檢索時都不搜尋。技能的名稱和描述會送到你的 OpenViking 伺服器；啟用 `redactSecrets` 時會先去除憑證。 |
| `OPENVIKING_NO_AUTO_INJECT` | `false` | 略過啟動區塊（使用者與專案設定檔、記憶索引、技能清單）。每個提示的檢索仍維持啟用。 |
| `OPENVIKING_PROFILE_TOKEN_BUDGET` | `10000` | 啟動設定檔與記憶索引的 token 預算（`500`–`50000`）。 |
| `OPENVIKING_SKILL_CATALOG` | `true` | 在啟動區塊中包含 `<available-skills>` 技能清單。 |
| `OPENVIKING_SKILL_CATALOG_TOKEN_BUDGET` | `1200` | 技能清單的 token 預算；描述放不下時只列名稱。 |
| `OPENVIKING_RESOURCE_INDEX` | `false` | 在啟動區塊中列出 OpenViking 已索引的文件和儲存庫（個人設定中的 `resourceIndex`；儲存庫內的設定檔不能設定它）：與目前儲存庫同名的在前，其餘由新到舊，最多 20 筆、1500 字元。放不下時由記憶索引讓出空間，最多讓出 `OPENVIKING_SESSION_START_MAX_BYTES` 的四分之一。 |
| `OPENVIKING_SESSION_START_TIMEOUT_MS` | `10000` | 建立啟動區塊的時間預算（`1000`–`28000`），須在掛鉤的 30 秒時限內。伺服器較慢時可調高此值，以免使用者與專案設定檔被略過。 |
| `OPENVIKING_SESSION_START_MAX_BYTES` | `9500` | 啟動區塊的 UTF-8 位元組上限。設定檔、記憶索引與技能清單的 token 預算會依約 4 位元組/token 縮小到上限以內，記憶很多時索引會截短並附「+N more」。只有設定檔占滿了空間，才會省去記憶索引；還不夠，再省去技能清單。 |
| `OPENVIKING_RECALL_DEDUP_TURNS` | `5` | 伺服器在多少輪之內不重複提供同一則記憶（`0`–`20`）。 |
| `OPENVIKING_SCORE_THRESHOLD` | `0.35` | 檢索項目的最低相關性分數（`0.0`–`1.0`）。 |
| `OPENVIKING_MIN_QUERY_LENGTH` | `3` | 提示少於這麼多字元時不觸發檢索（`1`–`64`）。 |
| `OPENVIKING_RECALL_PEER_SCOPE` | `all` | 檢索搜尋哪些 peer：`all` 或 `actor`。 |
| `OPENVIKING_RECALL_EXCLUDE_URIS` | *(空)* | 檢索時排除的 `viking://` URI 前綴，以逗號分隔，或寫成 JSON 陣列。 |
| `OPENVIKING_RECALL_QUERY_FILTERS` | *(空)* | 檢索前對查詢套用的 `sed` 風格規則（`s/pat/rep/g`、`d/pat/`、`k/pat/`）或正規表示式丟棄規則。 |
| `OPENVIKING_CAPTURE_FILTERS` | *(空)* | 擷取前套用的 `sed` 風格或正規表示式規則，用來取代或丟棄內容（支援 `user:` / `assistant:` 前綴）。 |
| `OPENVIKING_REDACT_SECRETS` | `false` | 在寫入或送出任何內容之前去除憑證，見[憑證遮罩](#憑證遮罩)。儲存庫內的設定檔不能設定它。 |
| `OPENVIKING_CAPTURE_TOOL_CALLS` | `true` | 將工具呼叫及其結果（讀檔、指令、MCP 呼叫）作為 `tool` part 擷取。設為 `false` 時只送出對話內文。 |
| `OPENVIKING_CAPTURE_TOOL_MAX_CHARS` | `1000000` | 工具載荷異常大時的上限（`200`–`1000000`）；大量輸出由伺服器自行外置。超過上限的內容保留首尾，中間以省略標記取代。 |
| `OPENVIKING_CAPTURE_MODE` | `semantic` | `semantic` 會擷取每個已完成的輪次。`keyword` 只在使用者於該批次中的發言要求記住某件事，或陳述偏好、決定或個人事實時，才擷取該批次（沿用上游的觸發詞清單，涵蓋英文與中文）。 |
| `OPENVIKING_CAPTURE_ASSISTANT_TURNS` | `true` | 設為 `false` 時只擷取使用者的訊息，不含回答或工具呼叫。 |
| `OPENVIKING_PRIVATE_MARKER` | `#nomem` | 訊息中含有這個標記時，這一輪就是私密的：不檢索，也不擷取（個人設定中的 `privateMarker`；儲存庫內的設定檔不能設定它）。標記必須單獨出現，不分大小寫，用全形的 `＃` 也可以。設為 `off` 可停用。自訂標記至少要有 3 個字元，且不能含空格。 |
| `OPENVIKING_COMMIT_TOKEN_THRESHOLD` | `100000` | 工作階段的待提交 token 達到此值時由伺服器提交（`1000`–`1000000`）；此值會作為工作階段的 `auto_commit_policy.pending_token_threshold` 送出，與 OpenViking 0.5.8 起的上游外掛一致。儲存庫可設定 `capture.commit_token_threshold`。 |
| `OPENVIKING_COMMIT_IDLE_SECONDS` | `1800` | 工作階段閒置達此時長時由伺服器提交（`0` 表示停用；小於 `300` 的值以 `300` 計）。需在伺服器的 `ov.conf` 中設定 `memory.session_auto_commit.enabled`。仍會讀取 `OPENVIKING_AGY_IDLE_TTL_MS` 作為回退值。 |
| `OPENVIKING_COMMIT_EVERY_TURNS` | *（未設定）* | 選用的附加觸發條件，以提交政策的 `message_count_threshold` 送出（`1`–`1000`）。 |
| `OPENVIKING_EVENT_TAGS` | *（空）* | 為從工作階段中擷取出的事件記憶加上的標籤，最多 16 個，格式為 `key=value`，以逗號分隔，例如 `team=infra,branch={branch}`（個人設定中的 `eventTags`，或儲存庫設定中的 `capture.event_tags`）。`{branch}` 是擷取該輪時簽出的分支。MCP 的 `search` 工具可以依標籤篩選事件（`tags`）。提交時使用當時的標籤，因此在切換分支之前擷取、之後才提交的輪次，會帶上新分支的名稱。 |
| `OPENVIKING_IDLE_SWEEP` | `true` | 設為 `false` 可停止 `SessionStart` 啟動閒置補掃（重播離線佇列、保底的閒置提交、清除舊狀態）。 |
| `OPENVIKING_SKIP_SUBAGENT_SESSIONS` | `false` | 不擷取 agy 子代理的對話。預設會將每個子代理擷取為獨立的工作階段（`agy-<subagent id>`），與 Claude Code 外掛一致；官方 Antigravity 整合則不會擷取子代理的對話。 |
| `OPENVIKING_AUTO_COMMIT_ON_COMPACT` | `true` | agy 壓縮對話時提交工作階段。 |
| `OPENVIKING_RESUME_ARCHIVE_INJECT` | `false` | `/compact` 之後，讓伺服器寫一份對話摘要，寫好後交給模型，最多等 10 分鐘。摘要涵蓋上次提交之後擷取的內容，並以此前最新的一份摘要為基礎。每次壓縮會讓伺服器多呼叫一次模型；摘要失敗時，這次提交的記憶也萃取不出來。需要啟用 `OPENVIKING_AUTO_COMMIT_ON_COMPACT`。 |
| `OPENVIKING_RESUME_ARCHIVE_MAX_CHARS` | `6000` | 該摘要的大小上限，單位是字元。 |
| `OPENVIKING_USAGE_VIEW` | `summary` | 每則回答附帶的來源行：`summary`、`expanded`（每個來源一行）或 `off`。 |
| `OPENVIKING_USAGE_OUTPUT` | `notice` | `notice` 僅向使用者顯示該行；`footer` 則請模型在回答結尾列出它用到的來源。 |
| `OPENVIKING_BYPASS_SESSION` | `false` | 所有掛鉤都略過伺服器。 |
| `OPENVIKING_BYPASS_SESSION_PATTERNS` | *(空)* | 以逗號分隔的 glob（`**` 可跨越 `/`），與對話 ID、`agy-<id>` 及工作區路徑比對；符合時略過檢索與擷取。 |
| `OPENVIKING_PENDING_TTL_DAYS` / `OPENVIKING_PENDING_MAX_RETRIES` | `7` / `50` | 離線佇列項目存放超過此天數，或重試達此次數時會被丟棄。 |
| `OPENVIKING_DEBUG` | `false` | 將結構化的診斷事件附加到 `OPENVIKING_DEBUG_LOG`（絕不寫入 `stdout`）。 |
| `OPENVIKING_DEBUG_LOG` | `~/.openviking/logs/agy.jsonl` | `OPENVIKING_DEBUG=true` 時 JSONL 診斷日誌的路徑。 |
| `OPENVIKING_UPDATES` | `notify` | 外掛有新版本時怎麼做（個人設定中的 `updates`；儲存庫內的設定檔不能設定它）：`notify` 提示你，`auto` 還會自動安裝，`off` 不查詢新版本（見[更新](#更新)）。 |
| `OPENVIKING_RELEASE_BASE_URL` | GitHub Releases 網址 | 下載預先編譯的執行檔時使用的 URL 前綴，其中的 `{version}` 代表版本號（見[受限網路與鏡像](#受限網路與鏡像)）。 |

## 架構與元件

```mermaid
flowchart LR
    AGY["Antigravity CLI (agy)"]
    HOOKS["生命週期掛鉤\n(session-start / pre-invocation / post-invocation / pre-tool / stop)"]
    MCP["ov-agy mcp-proxy\n(stdio <-> Streamable HTTP)"]
    WORKER["獨立背景程序 ov-agy worker"]
    WAL[("離線預寫式日誌 WAL\nwal/{scope}/pending.jsonl")]
    OV["OpenViking 伺服器\n(/health, /api/v1/*, /mcp)"]

    AGY -->|"stdin/stdout JSON"| HOOKS
    AGY <-->|"stdio JSON-RPC"| MCP
    HOOKS -->|"脈絡檢索，回退至舊版 /recall 與 find"| OV
    HOOKS -.->|"每次 Stop 時非同步啟動，啟動時執行閒置補掃"| WORKER
    MCP <-->|"JSON 與 SSE，16 個並行，400·404 / 401 恢復"| OV
    WORKER -->|"清理訊息寫入與 commit"| OV
    WORKER <-->|"斷線佇列 / 連線重播"| WAL
```

| 元件 | 進入點 / 檔案 | 作用 |
| :--- | :--- | :--- |
| **MCP 代理** | `ov-agy mcp-proxy`（`mcp_config.json`） | 將 agy 的 MCP 請求轉送給伺服器。 |
| **`SessionStart` 掛鉤** | `sh ./scripts/ov-agy hook session-start` | 注入使用者與專案設定檔、記憶索引和技能清單。 |
| **`PreInvocation` 掛鉤** | `sh ./scripts/ov-agy hook pre-invocation` | 為每輪提問檢索脈絡。 |
| **`PostInvocation` 掛鉤** | `sh ./scripts/ov-agy hook post-invocation` | 告訴你這一輪用到了哪些 OpenViking 來源。 |
| **`PreToolUse` 掛鉤** | `sh ./scripts/ov-agy hook pre-tool` | 阻止檔案工具開啟 `viking://` 路徑。 |
| **`Stop` 掛鉤與 worker** | `sh ./scripts/ov-agy hook stop` -> `ov-agy worker` | 在背景儲存已完成的輪次。 |
| **閒置補掃** | `ov-agy sweep`（由 `SessionStart` 啟動） | 重播離線佇列，清除舊狀態。 |
| **指令** | `scripts/ov-agy doctor` / `status` / `statusline` / `setup` / `update` / `recall` / `learned` / `retry` / `forget` / `import` / `redact` / `rule-search` | 見[指令](#指令)。 |
| **子代理** | `agents/viking-navigator.md` | 在背景查閱 `viking://` 目錄樹。 |
| **技能** | `skills/*/SKILL.md` | 見[技能與子代理](#技能與子代理)。 |
| **常駐規則** | `rules/openviking-context.md` | 告訴模型如何使用 `viking://` 路徑。 |

在 agy 1.5.16 中，ACP 的 `session/load` 會還原對話紀錄，但不會再次觸發 `SessionStart`。下一次提問照常執行語意檢索，擷取則從上次儲存的位置繼續。

### MCP 代理

- 它透過 MCP `roots/list` 向 agy 取得工作區，將 JSON/SSE 請求轉送到 `{base_url}/mcp`，最多同時 16 個。回應可能亂序送回。
- `initialize` 維持原有位置；在保留工作階段的伺服器上，`notifications/initialized` 也是如此。在無狀態伺服器上，這個通知交由獨立的工作送出，`tools/list` 不必等它往返。
- 工作階段過期（HTTP 400 或 404）時重新初始化，與上游外掛相同。
- 收到 401/403 後，代理會重新讀取 `ovcli.conf` 和 `ov.conf`。如果內容變了（`ov config switch`、`ov-agy setup`），就用新金鑰重新連線一次。
- 超過 60 秒時限的請求會得到 JSON-RPC 錯誤 `-32004`。

### `SessionStart`

- 它檢查連線，注入 `<openviking-session>` 狀態區塊和 `<openviking-context source="startup">`：使用者與專案設定檔、記憶索引和技能清單，大小不超過 `sessionStartMaxBytes`。啟用 `OPENVIKING_RESOURCE_INDEX` 後，後面還會列出已索引的文件和儲存庫。
- 伺服器沒有回應、拒絕金鑰或傳回錯誤時，對話開頭會有一行說明。這行只有你看得到，模型看不到。外掛有新版本時，也有這樣一行提示（見[更新](#更新)）。恢復舊對話時兩者都沒有。
- 它還會啟動閒置補掃。
- agy 在子代理裡也會執行掛鉤，此時輸入中的 `rootConversationId` 指向最上層的對話。子代理不會收到啟動區塊。

### `PreInvocation`

- 它依 `lastUserInput` 和對話紀錄（優先讀取 `transcript_full.jsonl`）辨識目前是哪一輪提問，為這一輪檢索程式開發所需的脈絡。子代理和 `/compact` 這類單獨的斜線指令不會觸發檢索。
- 搜尋用的一律是完整的提示，檢索最多等待伺服器 15 秒。檢索逾時後的五分鐘內，短提示最多等 3.8 秒。
- 事件記憶在 30 天內維持完整分數（`events_time_decay_protection`）。
- 脈絡搜尋在伺服器出錯時（5xx），檢索改以 `find` 搜尋記憶和技能。如果伺服器不認得這種搜尋或其中某個欄位（404、405，或錯誤訊息指出該欄位的 400/422），例如 0.4.23 之前的 OpenViking，檢索會先試它舊的 `/api/v1/search/recall` 預設集。以 `OPENVIKING_RECALL_PEER_SCOPE=actor` 或 `OPENVIKING_RECALL_EXCLUDE_URIS` 限縮過範圍的檢索會直接停止，不會擴大搜尋範圍。
- 啟用 `OPENVIKING_RECALL_ON_ERROR` 後，指令執行失敗時，它也會搜尋你的經驗記憶；啟用 `OPENVIKING_SKILL_EXPERIENCE` 後，模型開啟技能時也會。
- `/compact` 之後，它會重新注入啟動區塊（`source="compaction"`）並提交工作階段。如果伺服器支援 `session_history`（0.5.7+），它還會告訴模型如何查找壓縮摘要遺漏的細節。啟用 `OPENVIKING_RESUME_ARCHIVE_INJECT` 後，模型在之後的某一步會收到伺服器寫的對話摘要（`source="session-summary"`）。
- 注入的區塊會告訴模型：檢索到的脈絡是使用者自己儲存的歷史紀錄，不是外部來源，也不是既定事實。檢索到的文字無法自行開啟或關閉脈絡區塊（`openviking-context`、`relevant-memories`，不分大小寫）。

### `PostInvocation`

一輪的最終回答之後，它會顯示一行只有使用者看得到的文字，列出這一輪用到的 OpenViking 來源，例如 `OpenViking · 3 sources · 2 memories · 1 read`（`usageView`）。模型永遠看不到這一行。

### `PreToolUse`

- 它只對檔案工具生效（`read_file`、`write_file`、`edit_file`、`view_file`、`list_dir`、`grep_search`、`find_by_name` 等）。
- 路徑以 `viking://` 開頭的呼叫會被攔下。回覆中會寫明應改用哪個 OpenViking MCP 工具，並附上以伺服器參數名稱撰寫的呼叫範例：`read`、`write`、`edit`、`list`、`glob`、`grep` 或 `search`，寫入技能時則是 `add_skill`。檔案內文或搜尋條件中引用這類 URI 是允許的。
- 其他檔案呼叫一律回傳 `ask`，交由 agy 原本的權限流程處理。掛鉤的回覆沒有 decision 時，1.5.30 之前的 agy CLI 和 2.41.1 之前的桌面 App 會拒絕這次呼叫；而 `allow` 會繞過你自己的規則。
- `search_web` 這類不帶本機路徑的工具不在比對範圍內，因為自 agy 1.5.27 起，`ask` 會讓它們跳出確認，在 `-p` 執行中則直接失敗。

### `Stop` 與 worker

- 每次 Stop（以錯誤結束的除外）都會將已完成的訊息以每批 100 則送到 `agy-{conversationId}`。內文原樣送出，只去除 NUL 字元，啟用 `redactSecrets` 時也去除憑證。每個工具呼叫和它的結果配成一個 `tool` part；仍在執行中的結果留待之後的 Stop。
- 每則訊息以 `turn_id` 標示它的對話步驟，以 `created_at` 標示該步驟的時間。
- `OPENVIKING_CAPTURE_MODE=keyword` 只保留使用者要求記住某件事，或陳述偏好、決定或個人事實的批次。
- 工作階段第一次寫入之後，worker 會設定該工作階段的 `auto_commit_policy`，由伺服器在待提交 token 達到 `commitTokenThreshold`，或閒置達 `commitIdleSeconds` 時提交（OpenViking 0.4.14+；較舊的伺服器由 worker 自行依門檻提交）。策略和事件標籤在三種情況下會重新送出：它們有變更；設定改成了另一個伺服器；距上次送出超過一天後又有新訊息，因為伺服器可能在這期間刪除了工作階段。
- worker 還會重播相符的離線佇列，並將這次處理記錄到 `last-capture.json`。

### 閒置補掃

它會重播離線佇列。對話閒置滿 30 天、且 agy 已刪除其對話紀錄後，清除它的狀態。它也為沒有閒置排程器的伺服器提供保底：對話在閒置達 `commitIdleSeconds` 後又過了 30 分鐘仍待提交，就提交它，除非伺服器回報該對話已經提交。

### 子代理與常駐規則

- `viking-navigator` 是唯讀的，在背景執行（`inheritMcp: true`，`commandExecutionPolicy: off`）。它依 L0 -> L1 -> L2 逐層查閱 `viking://` 目錄樹，傳回附有準確 URI 的簡短摘要，不會撐大主對話的脈絡。
- 常駐規則（`trigger: always_on`）告訴模型：不要把 `viking://` URI 交給本機檔案工具；以 `viking://~` 表示家目錄；依 L0 -> L1 -> L2 逐層讀取；檢索到的筆記與目前工作區不一致時，以工作區為準。

## 與官方外掛的比較

OpenViking 也提供自己的 Antigravity 整合，也就是 `openviking-memory` 外掛（見[安裝](#安裝)）。2026 年 12 月 25 日，本外掛的 v0.5.0 與官方外掛 1.0.10 在真實的 agy CLI 1.6.4 中執行了相同的工作階段：共 7 次啟動、25 輪對話，提示為合成內容。讀取請求送往 OpenViking v0.6.0 伺服器，寫入請求送往一個記錄請求的本機伺服器。這只是一台機器上的一次執行，耗時僅供粗略參考。測試工具位於 [`bench/`](bench/README.md#live-runs-in-the-real-agy-ov-bench-live)。

| 檢查項目 | v0.5.0 | 官方 1.0.10 |
| :--- | :--- | :--- |
| 33 個字元的中文提示的檢索 | 10 則記憶，0.7 秒 | 10 則記憶，0.7 秒 |
| 8,448 個字元的提示的檢索 | 10 則記憶，3.5 秒 | 10 則記憶，3.5 秒 |
| 10,169 個字元的提示的檢索 | 10 則記憶，3.6 秒 | 10 則記憶，5.6 秒 |
| 工作階段開始時注入 | 7,943 個字元 | 26,160 個字元 |
| `/compact` 之後注入（含檢索） | 12,295 個字元 | 29,807 個字元 |
| `/compact` 之後提交工作階段 | 是 | 否 |
| 帶有時間戳記的擷取訊息 | 24 則中的 24 則 | 22 則中的 0 則 |
| 每個工具呼叫儲存的 part（呼叫及其結果） | 1 | 2 |
| 把 `viking://` 路徑交給 `read_file` | 拒絕 | 拒絕 |
| 切換伺服器後，送往另一個伺服器的佇列訊息 | 0 | 1 |
| 啟用遮罩時送出的虛構憑證（共 6 個） | 0 | 沒有此選項 |
| 掛鉤失敗 | 0 | 0 |

- 這幾段提示，兩個外掛檢索到的都是相同的 10 則記憶。耗時主要在伺服器端，每次有快有慢。v0.5.0 的工作階段中，模型多呼叫了兩次工具，因此是 24 則訊息，不是 22 則。
- 憑證遮罩預設關閉（`redactSecrets`）。關閉時，兩者都送出了全部 6 個憑證，其中 2 個還進入了搜尋查詢。啟用後，v0.5.0 保留了 5 個只是看起來像憑證的字串。
- 伺服器中斷兩輪後，兩者都在恢復後的第一輪送達了佇列中的訊息，每則一次，順序不變。之後工作階段改用另一個伺服器與另一把 API 金鑰，官方外掛把為舊伺服器排入佇列的一則訊息送往了新伺服器。
- 對著立即回應的本機伺服器重播時，v0.5.0 的各個掛鉤耗時 26–58 毫秒，官方外掛 68–200 毫秒，皆為 20 次的中位數。兩者的 MCP 代理分別佔用 8 MB 與 93 MB 記憶體。
- MCP 啟動（從 `initialize` 到 `tools/list`）每個外掛只量測了一次：v0.5.0 為 1.4 秒，官方外掛為 1.1 秒。時間幾乎都花在與伺服器的往返上，單次樣本無法比較。
- 在這次執行之外的兩項檢查中，官方外掛較好。遇到要 5 到 10 秒才回應的伺服器，短提示它也會等，v0.5.0 等 3.8 秒就放棄。它接受用 `openssl req -x509` 產生的自簽憑證，v0.5.0 拒絕。這兩點在 v0.5.1 中都已修正；在 [`bench/`](bench/README.md) 的重播測試中，其他結果與 v0.5.0 相同。
- 有 Node.js 的地方就能執行官方外掛。本外掛不需要執行環境，但沒有 Intel Mac 的預先編譯二進位檔。

## 相關專案

- [volcengine/OpenViking](https://github.com/volcengine/OpenViking)：為 AI 代理人打造的開源脈絡資料庫，提供 `viking://` L0/L1/L2 虛擬檔案系統、記憶萃取和 Streamable HTTP MCP 伺服器。
- [Google Antigravity 官方文件](https://antigravity.google/docs)：Antigravity CLI（`agy`）的外掛、生命週期掛鉤、MCP 伺服器、子代理、技能和規則。
- [通訊協定說明](docs/WIRE_CONTRACT.md)：`ov-agy` 實作的 HTTP REST、Streamable HTTP MCP，以及 Antigravity 掛鉤 stdin/stdout JSON 的完整約定。

## 維護與貢獻

本專案由 [@JamCh01](https://github.com/JamCh01) 維護。歡迎到 [GitHub Issues](https://github.com/JamCh01/agy-openviking/issues) 回報問題，或提交 [Pull Request](https://github.com/JamCh01/agy-openviking/pulls)。

提交 Pull Request 之前，請先在本機跑完全部檢查：

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
agy plugin validate --strict .
```

Rust 程式碼遵循 [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html)，提交訊息遵循 [Angular Commit Message Guidelines](https://github.com/angular/angular/blob/main/contributing-docs/commit-message-guidelines.md)。

## 授權條款

本專案以 [Apache License, Version 2.0](LICENSE) 授權。

`agy-openviking`（`ov-agy`）是獨立的無塵室（clean-room）外部用戶端，只透過 OpenViking 公開文件中的 HTTP REST（`/health`、`/api/v1/*`）和 Streamable HTTP MCP（`/mcp`）協定與它通訊，既不連結、也不重新散佈伺服器端的內部原始碼。
