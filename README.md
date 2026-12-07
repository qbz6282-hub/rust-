# 馭笈

以 Rust 從零建構的 AI 代理執行框架，不依賴任何第三方 AI SDK，直接實作多後端協議適配、原子化工具原語與容器隔離沙箱。

「馭」是駕馭，「笈」是書箱——把模型與工具收進一只可攜的箱子裡，讓它聽話地幹活。

## 核心特性

- **多後端統一適配**：OpenRouter、Ollama、LM Studio、DeepSeek、Coarena，以及任意 OpenAI 相容供應商（只需設定 `base_url` + `api_key` + `model`）
- **多模態**：Ctrl+V 直接貼上截圖、拖放圖片、系統原生選檔，圖片以 OpenAI 多模態格式送出（Ollama 自動轉成 `images` 欄位）
- **五大原子工具**：`bash`、`read_file`、`write_file`、`web_search`、`fetch_url`，模型可自主呼叫並依錯誤回饋多輪自我修正（上限 5 步）
- **四種執行環境**：WSL+Podman、Windows+Podman、WSL 無容器、Windows 無容器（Git Bash），可在介面一鍵切換，工具描述會同步反映當前環境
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
│         原子工具 → 容器執事 → Podman 沙箱     │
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
| `false` | `false` | Windows 無容器 | 透過 Git Bash 直接執行，檔案讀寫走原生 API |

工作目錄 `evidence_path` 支援 `C:/xxx`（Windows 寫法）與 `/mnt/c/xxx`（WSL 寫法），程式會依當前環境自動換算，容器內統一是 `/app`。也支援 `%USERPROFILE%`、`$HOME`、`~` 展開，例如預設值 `%USERPROFILE%/coding_tools_workspace`；目錄不存在時會自動建立。

### 發行包差異

| 檔案 | 內容 |
|---|---|
| `coding_tools-vX.Y.Z-windows-x64.zip` | `coding_tools.exe` + `config.json`，需自備 Podman／WSL／Git Bash |
| `coding_tools-vX.Y.Z-windows-x64-podman.zip` | 同上，另附可攜版 `podman\`，解壓即具備 Windows+Podman 環境 |

整合版會優先使用 exe 旁的 `podman\podman.exe`；首次執行容器工具時會自動 `podman machine init`（需下載 VM 映像，約數分鐘）並啟動，之後閒置會自行停止、再次使用時自動喚醒。

## 設定

複製 `config.example.json` 為 `config.json` 後填入金鑰。`config.json` 已被 `.gitignore` 排除，不會進版控。

通用供應商範例：

```json
"providers": {
  "groq": {
    "name": "Groq",
    "base_url": "https://api.groq.com/openai/v1",
    "api_key": "gsk_...",
    "model": "llama-3.3-70b-versatile"
  }
}
```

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

## 外觀

工具列的「外觀」可調背景、面板、文字、強調色與陰影，內建深夜／終端／紙張／藍灰四套預設，設定會寫回 `config.json` 的 `appearance` 節點。

在聊天區**拖曳選取文字**，放開後會浮出工具列，可給那一則訊息上色或加陰影底色；右鍵也有同一組選項。「清空對話」會一併清掉這些樣式。

## 命令列指令

| 指令 | 說明 |
|---|---|
| `後端 <名稱>` | 切換後端 |
| `供應商 <名稱>` | 切換通用供應商 |
| `模型 <名稱>` | 覆寫模型 |
| `工具 on\|off\|auto` | 工具策略 |
| `清空` | 清空當前會話 |
| `診斷` | 印出環境自檢報告（路徑換算、podman／Git Bash 偵測、實跑 `pwd`） |

## 授權

本專案為教學與競賽用途。
