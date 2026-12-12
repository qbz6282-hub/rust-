# 馭笈

以 Rust 從零建構的 AI 代理執行框架，不依賴任何第三方 AI SDK，直接實作多後端協議適配、原子化工具原語與容器隔離沙箱。

「馭」是駕馭，「笈」是書箱——把模型與工具收進一只可攜的箱子裡，讓它聽話地幹活。

## 核心特性

- **後端分兩類**：`deepseek`、`coarena` 是為本專案調過的專屬後端（下拉選單標為「推薦」）；其餘全部走通用後端，只要在 `config.json` 的 `providers` 填 `base_url` + `api_key` + `model`，OpenRouter、Ollama、LM Studio、Groq、Together… 都是同一條路
- **多模態**：Ctrl+V 直接貼上截圖、拖放圖片、系統原生選檔，圖片以 OpenAI 多模態格式送出
- **五大原子工具**：`bash`、`read_file`、`write_file`、`web_search`、`fetch_url`，模型可自主呼叫並依錯誤回饋多輪自我修正（上限 5 步）
- **四種執行環境**：WSL+Podman、Windows+Podman、WSL 無容器、Windows 無容器（Git Bash），可在介面一鍵切換，工具描述會同步反映當前環境；四種差異收斂在 `執行環境` trait，加第五種不用改動執行流程
- **三層縱深防禦**：路徑穿越阻斷、高風險指令黑名單、Podman 容器隔離（含 30 秒超時熔斷）
- **依工具意圖動態掛載**：`read_file` 強制唯讀（`:ro`），寫入類工具才開放寫入
- **任意磁碟與目錄**：內建目錄瀏覽器，可切換 C:/D: 等任意磁碟及其子目錄，執行期即時生效
- **腳本走 stdin**：避開 Windows 命令列 32767 字元上限，寫入大檔案不再被截斷
- **跨輪次談資**：以 `<shared_memory>` 標籤注入系統提示詞，支援追加與重寫兩種模式
- **多會話管理**：各自獨立的上下文與談資，可選持久化至 `sessions.json`
- **零拷貝解析**：API 回應以 `Cow<'a, str>` 借用網路緩衝區，無差異時原樣回傳
- **圖形介面**：egui 立即模式 GUI，Tokio 執行時完全封裝於背景執行緒，介面不凍結

## 架構

```
┌──────────────────────────────────────────────┐
│ 第一層  gui.rs   前景 GUI 執行緒（egui）      │
│         ↕ mpsc 雙向通道                       │
│         背景 Tokio 工作執行緒（ai-worker）    │
├──────────────────────────────────────────────┤
│ 第二層  adapter.rs  多後端統一協議適配層      │
│         後端適配器 Trait + 各供應商實作       │
├──────────────────────────────────────────────┤
│ 第三層  main.rs + adapter.rs                 │
│         原子工具 → 容器執事 → 執行環境 trait  │
└──────────────────────────────────────────────┘
```

## 專案結構

```
.
├── src/
│   ├── main.rs       程式入口、資料結構定義、CLI 模式
│   ├── adapter.rs    多後端適配、工具執行、容器執事、安全防線
│   └── gui.rs        egui 圖形介面、背景工作執行緒、會話管理
├── docs/             開發文件（原始說明、分支說明、開發紀錄）
├── archive/          製作歷程存檔（v1~v3 各階段草稿與模型產物，供追溯演進）
├── config.example.json   設定範本（不含金鑰）
├── Cargo.toml
└── README.md
```

> `archive/` 保留各階段草稿（v1 初稿 → v2 沙箱 → v3 適配/介面），僅供了解開發演進，非可執行版本。

## 建置與執行

> 已經下載發行包、沒有要自己編譯的人，直接跳到 [整合版：解壓後怎麼用](#整合版解壓後怎麼用)。

從原始碼建置：

```bash
cargo build --release
cp config.example.json config.json   # 填入 API 金鑰
./target/release/coding_tools              # 圖形介面（Windows 為 coding_tools.exe）
./target/release/coding_tools --cli coarena   # 命令列模式
```

`config.json` 的尋找順序是「執行檔旁 → 當前工作目錄」，所以把 exe 和設定檔放一起就能從任何地方啟動。

### 環境需求

- Rust 1.85+（edition 2024）
- 沙箱（可選）：Podman，或 WSL2 + Podman
- 無沙箱時可切換為本機直接執行（安全性較低，僅建議於受控環境使用）

### 四種執行環境

`config.json` 的 `container` 節點決定環境，介面上亦可直接切換：

| `use_wsl` | `use_podman` | 環境 | 說明 |
|---|---|---|---|
| `true` | `true` | WSL + Podman | 需先安裝 WSL2 發行版與 podman |
| `false` | `true` | Windows + Podman | 使用 Windows 版 podman，會自動啟動 `podman machine` |
| `true` | `false` | WSL 無容器 | 直接在 WSL 內執行，路徑自動轉為 `/mnt/c/...` |
| `false` | `false` | Windows 無容器 | 需要 bash：內建 `gitbash\` 或系統的 Git for Windows |

工作目錄 `evidence_path` 支援 `C:/xxx`（Windows 寫法）與 `/mnt/c/xxx`（WSL 寫法），程式會依當前環境自動換算，容器內統一是 `/app`。也支援 `%USERPROFILE%`、`$HOME`、`~` 展開，例如預設值 `%USERPROFILE%/coding_tools_workspace`；目錄不存在時會自動建立。

### 發行包差異

| 檔案 | 內容 | 解壓後 | 適合誰 |
|---|---|---|---|
| `coding_tools-vX.Y.Z-windows-x64.zip` | exe + `config.json` + `README.txt` | 7 MB | 已經有 WSL／Podman／Git Bash 的人 |
| `coding_tools-vX.Y.Z-windows-x64-podman.zip` | 同上 + 可攜版 `podman\` | 71 MB | 不想另外裝 Podman 的人 |
| `coding_tools-vX.Y.Z-windows-x64-full.zip` | 同上 + `gitbash\` | 102 MB | **什麼都不想裝，解壓就能跑** |

`gitbash\` 是從 Git for Windows 抽出來的最小執行環境（bash + coreutils + msys2 執行庫），已經去掉 git 本體與 ssh，所以只有 32 MB。

### 內建 Git Bash

整合版會**優先**使用 exe 旁的 `gitbash\usr\bin\bash.exe`，不需要安裝 Git for Windows，也不用改任何環境變數——程式啟動 bash 時會自動把它自己的 `usr\bin` 補進 `PATH`（`bash -s` 是非互動模式，不會讀 `/etc/profile`，不補 PATH 的話 `ls`、`cat`、`grep` 全部找不到）。

優先順序：

1. 環境變數 `GIT_BASH`（想用自己裝的 Git 就設這個）
2. exe 旁的 `gitbash\` 或 `git\`
3. 系統的 `C:\Program Files\Git\...`
4. `PATH` 上的 `bash`

> **只有「Windows 無容器」模式會用到它。** 用 Windows + Podman 時，指令是在容器的 Linux 裡執行，跟 `gitbash\` 完全無關。它存在的意義是：當學校電腦沒開虛擬化、`podman machine` 起不來時，還有一個能用的備援模式。

`gitbash\` 內的 bash 與 coreutils 來自 Git for Windows，授權為 GPLv2／GPLv3，原始碼在 <https://github.com/git-for-windows/git>，`gitbash\LICENSE.txt` 保留了授權全文。

### 整合版：解壓後怎麼用

以下命令都在解壓出來的資料夾裡執行（`podman\` 必須跟 `coding_tools.exe` 同層，搬動時要整個資料夾一起搬）。

**1. 填金鑰**：用記事本打開 `config.json`，至少填一個後端的 `api_key`：

```bat
notepad config.json
```

**2. 建立並啟動 podman machine**（只需做一次，會下載 VM 映像，依網速數分鐘）：

```bat
podman\podman.exe machine init
podman\podman.exe machine start
```

> 跳過這步也可以——第一次用到 `bash` 工具時程式會自動做，只是看不到進度，會覺得卡住。
> 如果 machine 已經存在，`init` 會回 `machine already exists`，直接忽略、接著跑 `start` 就好。

**3. 先拉好沙箱映像**（可選，但強烈建議，不然第一次執行工具會卡在拉取）：

```bat
podman\podman.exe pull docker.io/library/python:3.12-slim
podman\podman.exe pull docker.io/library/rust:1-slim-bookworm
```

**4. 環境自檢**（確認路徑換算、podman 位置、容器能不能跑）：

```bat
coding_tools.exe --cli
```

進入後輸入 `診斷`，看完輸入 `跑路` 離開。正常的話會看到 `模式：Windows + Podman 容器`、`podman 路徑：...\podman\podman.exe`，以及一段 `執行成功 (狀態碼 0)`。

**5. 啟動圖形介面**：直接雙擊 `coding_tools.exe`，或

```bat
coding_tools.exe
```

#### 日常操作

`podman machine` 閒置一段時間會自己停掉，程式下次用到時會自動喚醒（約 10 秒）。想手動控制：

```bat
podman\podman.exe machine list
podman\podman.exe machine start
podman\podman.exe machine stop
```

> 注意：請一律用 `podman\podman.exe` 這種相對路徑。直接打 `podman` 會用到系統 PATH 裡的版本，兩邊的 machine 設定可能不同，症狀會很怪。

VM 映像與 machine 資料放在 `%USERPROFILE%\.local\share\containers\podman\`，佔幾百 MB 到數 GB。要徹底清掉：

```bat
podman\podman.exe machine rm -f podman-machine-default
```

#### 常見錯誤對照

| 訊息 | 意思 | 怎麼處理 |
|---|---|---|
| `Cannot connect to Podman` | machine 沒啟動 | `podman\podman.exe machine start` |
| `ssh: rejected: connect failed ("open failed")` | machine 顯示執行中，但 VM 內的服務沒起來 | `machine stop` → `machine start`；再不行 `wsl --shutdown`，然後重新 `machine start` |
| `proxyconnect ... connection refused` | machine 是獨立 VM，連不到 `127.0.0.1` 的代理 | 關掉系統代理，或改用「WSL + Podman」模式 |
| `工作目錄不存在` | `evidence_path` 指向不存在的資料夾 | 介面上方「工作目錄」按鈕重新選，或直接輸入 `C:\` |

想改用自己系統已裝的 Podman，把 `podman\` 資料夾整個刪掉即可——程式找不到可攜版就會退回 PATH 上的 `podman`。

## 設定

複製 `config.example.json` 為 `config.json` 後填入金鑰。`config.json` 已被 `.gitignore` 排除，不會進版控。

### 兩種後端

| 類別 | 有哪些 | 說明 |
|---|---|---|
| 專屬後端 | `deepseek`、`coarena` | 端點與預設模型都寫死了，選了就能用；DeepSeek 還多兩個服務端工具（`deepseek_web_search`、`deepseek_read_url`）。GUI 下拉選單標為「推薦」 |
| 通用後端 | `providers` 裡的任何一個 | 只要 `base_url` + `model`（本機服務可不填 `api_key`）。OpenRouter、Ollama、LM Studio、Groq、Together 都走這條 |

通用供應商範例：

```json
"providers": {
  "groq": {
    "name": "Groq",
    "base_url": "https://api.groq.com/openai/v1",
    "api_key": "gsk_...",
    "model": "llama-3.3-70b-versatile"
  },
  "ollama": {
    "name": "Ollama",
    "base_url": "http://localhost:11434/v1",
    "api_key": "",
    "model": "qwen2.5vl:7b"
  }
}
```

用哪一個由 `generic_provider` 決定：

```json
"backend": "generic",
"generic_provider": "ollama"
```

> **從舊版升級**：早期 `openrouter`／`ollama`／`lmstudio` 是獨立後端，各自有頂層設定節點。現在啟動時會自動把它們搬進 `providers`（`host` 會補上 `/v1` 變成 `base_url`），並把 `backend` 改成 `generic`，金鑰與模型都保留。指令 `後端 ollama` 也還能用，會自動指定供應商。
>
> 代價：Ollama 的原生 `/api/chat` 不再使用（含 `images` 欄位與 `tool_name` 回覆格式），一律走 `/v1` 相容介面。多模態仍可用，只是改用標準的 `image_url`。

## 串流

有些本地推理引擎只實作 SSE，收到非串流請求會直接掛住。把 `config.json` 頂層的 `stream` 設成 `"1"` 就會改用串流：

```json
"stream": "1",
"timeout_secs": 300
```

串流只是**傳輸層的事**：收到的 `data:` 片段會被黏回一般回應的形狀（含工具呼叫的 `arguments` 分片累加），上層的訊息解析與工具執行完全不必知道自己是不是串流來的。所以介面上不會看到「逐字浮現」的效果——要的是相容性，不是打字機動畫。

想用環境變數的話是 `AI_STREAM=1`。

## 多模態

三種把圖片交給模型的方式，都在圖形介面裡：

| 方式 | 操作 |
|---|---|
| 貼上 | 截圖後在輸入框按 `Ctrl+V`（剪貼簿有圖就自動變成附件） |
| 選檔 | 點輸入列右側「圖片」，開系統原生選檔視窗（可多選） |
| 拖放 | 把圖片檔直接拖進視窗；拖資料夾則是切換工作目錄 |

圖片會以 `data:image/png;base64,...` 內嵌，請求時組成 OpenAI 多模態陣列：

```json
{"role":"user","content":[
  {"type":"text","text":"這張電路圖哪裡接錯？"},
  {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBOR..."}}
]}
```

Ollama 原生 `/api/chat` 不吃這種格式，會自動拆成 `content`（字串）+ `images`（純 base64 陣列）。

幾點限制：

- 單張上限 4 MB，超過會擋下來（多半是整頁截圖，base64 之後會把上下文撐爆）
- 支援 PNG／JPEG／GIF／WebP，靠檔頭判斷而不是副檔名
- 圖片不會寫進 `sessions.json`：一張截圖的 base64 就上 MB，存下去會讓存檔爆掉；重開後圖片消失，但文字脈絡仍在
- 模型本身要看得懂圖（例如 `qwen2.5vl`、`llava`、`gpt-4o` 這類），純文字模型收到圖只會忽略或報錯

## 沙箱映像

`bash` 工具預設依指令猜映像（出現 `cargo`／`rustc` 用 Rust，其餘用 Python）：

```json
"container": {
  "image": "",
  "image_python": "docker.io/library/python:3.12-slim",
  "image_rust": "docker.io/library/rust:1-slim-bookworm"
}
```

猜測天生不可靠——`cargo` 這個字也可能出現在別的地方，而且 Rust 映像沒有 Python、Python 映像沒有 gcc。**同一次任務要混用多種語言時，自己烤一個合一映像**，填進 `image` 就一律用它：

```dockerfile
FROM docker.io/library/rust:1-slim-bookworm
RUN apt-get update && \
    apt-get install -y --no-install-recommends python3 python3-pip python3-pytest && \
    rm -rf /var/lib/apt/lists/*
WORKDIR /app
```

```bash
podman build -t quanji-sandbox:latest -f sandbox.Dockerfile .
```

```json
"container": { "image": "localhost/quanji-sandbox:latest" }
```

代價是映像大不少（Rust 基底約 700 MB，再加 Python 約 150 MB），第一次拉取會久一點；好處是工具鏈齊全，不會再因為「這條指令剛好需要另一個語言」而失敗。

## Arduino

完整版（`-full.zip`）的 `tools\` 底下附了 `arduino-cli.exe`，模型可以直接編譯與燒錄 Arduino。

```bash
arduino-cli board list                                  # 找埠號與 FQBN
arduino-cli compile --fqbn arduino:avr:uno Blink        # 編譯
arduino-cli upload -p COM3 --fqbn arduino:avr:uno Blink # 燒錄
```

`tools\` 會被自動加進 `PATH`，模型不必寫完整路徑。

### 核心不用另外裝

`arduino-cli` 預設讀 `%LOCALAPPDATA%\Arduino15`，跟 Arduino IDE 是同一個位置。所以只要電腦裝過 Arduino IDE（2.x），AVR 核心就已經在了：

```bash
arduino-cli core list
# ID          Installed Latest Name
# arduino:avr 1.8.8     1.8.8  Arduino AVR Boards
```

沒裝過 IDE 的機器才需要 `arduino-cli core install arduino:avr`（約 245 MB）。

> **燒錄只能用「Windows 無容器」模式。** `upload` 要透過 COM 埠跟板子講話，容器裡得靠 usbipd-win 做 USB 直通，拔插一次就要重綁，不實用。編譯可以在任何模式，燒錄請切到 Git Bash 模式。
>
> ESP32 這類非 AVR 的板子要先 `arduino-cli core install esp32:esp32`，那包約 2.5 GB，沒有預裝。

## 外觀

工具列的「外觀」可調背景、面板、文字、強調色與陰影，內建深夜／終端／紙張／藍灰四套預設，設定會寫回 `config.json` 的 `appearance` 節點。

在聊天區**拖曳選取文字**，放開後會浮出工具列，可給那一則訊息上色或加陰影底色；右鍵也有同一組選項。「清空對話」會一併清掉這些樣式。

## 命令列指令

| 指令 | 說明 |
|---|---|
| `後端 <名稱>` | 切換後端（`deepseek`／`coarena`／`generic`；舊的 `ollama`、`openrouter`、`lmstudio` 仍可用，會自動轉成對應供應商） |
| `供應商 <名稱>` | 切換通用供應商 |
| `模型 <名稱>` | 覆寫模型 |
| `工具 on\|off\|auto` | 工具策略 |
| `清空` | 清空當前會話 |
| `診斷` | 印出環境自檢報告（路徑換算、podman／Git Bash 偵測、實跑 `pwd`） |

## 授權

本專案為教學與競賽用途。
