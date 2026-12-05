# 輕量級多後端安全沙箱系統

以 Rust 從零建構的 AI 代理執行框架，不依賴任何第三方 AI SDK，直接實作多後端協議適配、原子化工具原語與容器隔離沙箱。

## 核心特性

- **多後端統一適配**：OpenRouter、Ollama、LM Studio、DeepSeek、Coarena，以及任意 OpenAI 相容供應商（只需設定 `base_url` + `api_key` + `model`）
- **四大原子工具**：`bash`、`read_file`、`write_file`、`web_search`，模型可自主呼叫並依錯誤回饋多輪自我修正（上限 5 步）
- **三層縱深防禦**：路徑穿越阻斷、高風險指令黑名單、Podman 容器隔離（含 30 秒超時熔斷）
- **依工具意圖動態掛載**：`read_file` 強制唯讀（`:ro`），寫入類工具才開放寫入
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
./target/release/coding_tools          # 圖形介面
./target/release/coding_tools --cli coarena   # 命令列模式
```

### 環境需求

- Rust 1.85+（edition 2024）
- 沙箱（可選）：Podman，或 WSL2 + Podman
- 無沙箱時可切換為本機直接執行（安全性較低，僅建議於受控環境使用）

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

## 命令列指令

| 指令 | 說明 |
|---|---|
| `後端 <名稱>` | 切換後端 |
| `供應商 <名稱>` | 切換通用供應商 |
| `模型 <名稱>` | 覆寫模型 |
| `工具 on\|off\|auto` | 工具策略 |
| `清空` | 清空當前會話 |

## 授權

本專案為教學與競賽用途。
