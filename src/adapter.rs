//! ==================================================================
//! 多後端統一適配器 (Unified Multi-Backend Adapter)
//! ==================================================================
//! 把各家後端格式收斂成同一份內部格式（OpenAI Chat Completions）：
//!
//!   ┌───────────────┬───────────────────────────────┬──────────────────┐
//!   │ 後端           │ 線路格式                      │ 鑑權             │
//!   ├───────────────┼───────────────────────────────┼──────────────────┤
//!   │ 1 OpenRouter  │ OpenAI 相容 + 雲端路由標頭      │ Bearer API Key  │
//!   │ 2 Ollama      │ /v1 相容（預設）或 /api/chat 原生│ 佔位 Bearer     │
//!   │ 3 LM Studio   │ OpenAI 相容 / 本地             │ 佔位 Bearer      │
//!   │ 4 DeepSeek    │ OpenAI 相容 + 服務端工具       │ Bearer API Key  │
//!   └───────────────┴───────────────────────────────┴──────────────────┘
//!
//! 設計重點：
//!  * 適配器只做「格式翻譯」，HTTP 傳輸統一由 `寄柬()`函數來處理。
//!  * 若回覆無需改寫，`正規化響應()` 會把原始位元組**原封不動**交回，
//!    main.rs 的零拷貝反序列化（Cow 借用網路緩衝區）因此得以保留。
//!  * 工具請求為**可選**：`工具策略 = on / off / auto`。
//!    auto 會向後端查詢模型能力（Ollama 用 /api/show 的 capabilities
//!    是否含 "tools"）；查不到時用保守值。off 時 `寄柬()` 會把請求裡
//!    的 tools、tool_calls、tool 角色訊息全部清掉，送到模型的是純文字。
//!  * 設定優先順序：命令列/REPL > 環境變數 > config.json > 內建預設。
//!    在 Windows 上直接改 config.json 即可，不必設環境變數。

use crate::{對話請求, 結局};
use base64::{engine::general_purpose, Engine as _};
use reqwest::Client;
use serde_json::{json, Value};
use std::env;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

// ==============================
// 執行狀態監控（GUI 三個監控按鈕的資料來源）
// ==============================
static 攔截次數: AtomicU64 = AtomicU64::new(0);
static 容器執行次數: AtomicU64 = AtomicU64::new(0);
static 容器成功次數: AtomicU64 = AtomicU64::new(0);
static 容器失敗次數: AtomicU64 = AtomicU64::new(0);
static 容器熔斷次數: AtomicU64 = AtomicU64::new(0);
static 最近容器狀態: Mutex<String> = Mutex::new(String::new());
/// 這個環境是否支援 cgroup 資源限制；不支援時就不再帶 --memory／--cpus
static CGROUP可用: AtomicBool = AtomicBool::new(true);

// 工作目錄（容器內 /app 的掛載來源）。設定值() 走 OnceLock 快取，
// 無法在執行期變更，因此另設一層可覆寫的鎖，GUI 切換磁碟／目錄時即時生效。
static 證據覆寫: Mutex<Option<String>> = Mutex::new(None);

/// 展開路徑中的環境變數與 `~`：`%USERPROFILE%/work`、`$HOME/work`、`~/work`。
/// 發行包的預設值用 `%USERPROFILE%` 寫，使用者解壓到哪台機器都能直接用。
fn 展開路徑(原始: &str) -> String {
    let mut 結果 = 原始.trim().replace('\\', "/");
    // %VAR% 形式（Windows 慣用）
    while let (Some(左), Some(右)) = (結果.find('%'), 結果.rfind('%')) {
        if 左 >= 右 {
            break;
        }
        let 名 = 結果[左 + 1..右].to_string();
        match std::env::var(&名) {
            Ok(值) => 結果 = format!("{}{}{}", &結果[..左], 值.replace('\\', "/"), &結果[右 + 1..]),
            Err(_) => break,
        }
    }
    // $VAR 形式
    if let Some(尾) = 結果.strip_prefix('$') {
        let (名, 剩) = match 尾.find('/') {
            Some(位) => (&尾[..位], &尾[位..]),
            None => (尾, ""),
        };
        if let Ok(值) = std::env::var(名) {
            return format!("{}{}", 值.replace('\\', "/"), 剩);
        }
    }
    // ~ 形式
    if let Some(尾) = 結果.strip_prefix('~') {
        let 家 = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        if !家.is_empty() {
            return format!("{}{}", 家.replace('\\', "/"), 尾);
        }
    }
    結果
}

/// 目前生效的工作目錄；未覆寫時回退到 config.json 的 evidence_path
pub fn 證據路徑現值() -> String {
    if let Ok(鎖) = 證據覆寫.lock() {
        if let Some(路徑) = 鎖.as_ref() {
            return 路徑.clone();
        }
    }
    展開路徑(&設定值("", "evidence_path", "AI_EVIDENCE_PATH", "C:/善"))
}

/// GUI 顯示用：一律換成 Windows 寫法（/mnt/c/善 → C:/善），
/// 否則目錄瀏覽器拿到 /mnt/... 這種路徑會開不起來。
pub fn 工作目錄顯示() -> String {
    轉為windows路徑(&證據路徑現值())
}

/// 切換工作目錄：更新記憶體中的覆寫值並寫回 config.json
pub fn 設證據路徑(路徑: &str) {
    let 正規 = 路徑.trim().replace('\\', "/");
    if 正規.is_empty() {
        return;
    }
    if let Ok(mut 鎖) = 證據覆寫.lock() {
        *鎖 = Some(正規.clone());
    }
    設值("", "evidence_path", &正規);
}

/// GUI 監控按鈕用：回傳目前攔截與容器生命週期統計
pub fn 執行狀態快照() -> Value {
    let 最近 = 最近容器狀態.lock()
        .map(|s| if s.is_empty() { "尚未執行容器".to_string() } else { s.clone() })
        .unwrap_or_else(|_| "讀取失敗".to_string());
    let (用wsl, 用podman) = 環境狀態();
    json!({
        "攔截危險指令次數": 攔截次數.load(Ordering::Relaxed),
        "容器執行次數": 容器執行次數.load(Ordering::Relaxed),
        "容器成功次數": 容器成功次數.load(Ordering::Relaxed),
        "容器失敗次數": 容器失敗次數.load(Ordering::Relaxed),
        "容器熔斷次數": 容器熔斷次數.load(Ordering::Relaxed),
        "最近容器狀態": 最近,
        "作業系統": if 用wsl { "WSL" } else { "Windows" },
        "沙箱": if 用podman { "Podman" } else { "無（本機直接執行）" },
    })
}

// ---- 執行環境切換：作業系統(WSL/Windows) 與 沙箱(Podman/無) 兩獨立開關 ----
fn 環境鎖() -> &'static Mutex<(bool, bool)> {
    static E: OnceLock<Mutex<(bool, bool)>> = OnceLock::new();
    E.get_or_init(|| {
        let 用wsl = 設定布林("container", "use_wsl", "PODMAN_USE_WSL", true);
        let 用podman = 設定布林("container", "use_podman", "PODMAN_USE", true);
        Mutex::new((用wsl, 用podman))
    })
}

/// 回傳 (是否用 WSL, 是否用 Podman)
pub fn 環境狀態() -> (bool, bool) {
    環境鎖().lock().map(|g| *g).unwrap_or((false, true))
}

/// config.json 的位置：優先取執行檔旁的那份（發行包就是 exe + config.json 放一起），
/// 找不到才回退到當前工作目錄（開發時 cargo run／cargo test 走這條）。
/// 只認 CWD 的話，使用者從捷徑或別的目錄啟動就會讀不到自己的設定。
pub fn 設定檔位置() -> &'static str {
    static 位置: OnceLock<String> = OnceLock::new();
    位置.get_or_init(|| {
        if let Ok(執行檔) = std::env::current_exe() {
            if let Some(目錄) = 執行檔.parent() {
                let 候選 = 目錄.join("config.json");
                if 候選.is_file() {
                    return 候選.to_string_lossy().to_string();
                }
            }
        }
        "config.json".to_string()
    })
}

/// 執行期設定單一鍵值並寫回 config.json（供 GUI 切換通用供應商等使用）。
/// 節點為空字串代表寫在頂層。
/// 把值塞進設定樹的指定節點；節點不存在就順手建一個空物件。
/// 抽成純函式是為了能測：`設值` 會直接寫真正的 config.json，測試不能碰。
fn 設值進(設定: &mut Value, 節點: &str, 鍵: &str, 值: &str) -> bool {
    if !設定.is_object() {
        return false;
    }
    if 節點.is_empty() {
        return match 設定.as_object_mut() {
            Some(物件) => {
                物件.insert(鍵.to_string(), json!(值));
                true
            }
            None => false,
        };
    }
    if 設定.get(節點).is_none() {
        設定[節點] = json!({});
    }
    match 設定.get_mut(節點).and_then(Value::as_object_mut) {
        Some(物件) => {
            物件.insert(鍵.to_string(), json!(值));
            true
        }
        None => false,
    }
}

pub fn 設值(節點: &str, 鍵: &str, 值: &str) {
    if let Ok(文字) = std::fs::read_to_string(設定檔位置()) {
        if let Ok(mut 設定) = serde_json::from_str::<Value>(&文字) {
            if 設值進(&mut 設定, 節點, 鍵, 值) {
                // 這裡一定要寫回整份 `設定`，不能只寫該節點：
                // 只寫節點會把 config.json 換成只剩那一小塊，其餘設定（含 API 金鑰）全部消失。
                let _ = std::fs::write(
                    設定檔位置(),
                    serde_json::to_string_pretty(&設定).unwrap_or_default(),
                );
            }
        }
    }
}

/// 切換環境並寫回 config.json（prototype 用，不做完整 config 重寫）
pub fn 設環境(用wsl: bool, 用podman: bool) {
    if let Ok(mut g) = 環境鎖().lock() {
        *g = (用wsl, 用podman);
    }
    if let Ok(文字) = std::fs::read_to_string(設定檔位置()) {
        if let Ok(mut 設定) = serde_json::from_str::<Value>(&文字) {
            if let Some(c) = 設定.as_object_mut() {
                let container = c.entry("container").or_insert_with(|| json!({}));
                if let Some(co) = container.as_object_mut() {
                    co.insert("use_wsl".into(), json!(用wsl));
                    co.insert("use_podman".into(), json!(用podman));
                }
            }
            let _ = std::fs::write(設定檔位置(), serde_json::to_string_pretty(&設定).unwrap_or_default());
        }
    }
}

fn 全域設定() -> &'static Value {
    static 設定: OnceLock<Value> = OnceLock::new();
    設定.get_or_init(|| {
        std::fs::read_to_string(設定檔位置())
            .ok()
            .and_then(|文字| serde_json::from_str(&文字).ok())
            .unwrap_or(json!({}))
    })
}

fn 設定路徑(節點: &str, 鍵: &str) -> String {
    if 節點.is_empty() {
        format!("/{}", 鍵)
    } else {
        format!("/{}/{}", 節點, 鍵)
    }
}

/// 優先順序：環境變數 > config.json > 內建預設
pub fn 設定值(節點: &str, 鍵: &str, 環境鍵: &str, 預設: &str) -> String {
    if let Ok(值) = env::var(環境鍵) {
        return 值;
    }
    match 全域設定().pointer(&設定路徑(節點, 鍵)) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => 預設.to_string(),
    }
}

pub fn 設定布林(節點: &str, 鍵: &str, 環境鍵: &str, 預設: bool) -> bool {
    let 預設值 = if 預設 { "1" } else { "0" };
    matches!(
        設定值(節點, 鍵, 環境鍵, 預設值)
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum 後端種類 {
    /// 專屬協議，另有服務端工具（web_search / read_url）
    DeepSeek,
    Coarena,
    /// 通用 OpenAI 相容後端：只要 config 的 providers 提供 base_url + api_key + model。
    /// OpenRouter、Ollama、LM Studio 都走這條（它們的 /v1 都是相容格式）。
    通用,
}

impl 後端種類 {
    /*pub fn 給與(self)->&'static str{
match self{
            後端種類::OpenRouter=>"OpenRouter",
            後端種類::Ollama=>"Ollama",
            後端種類::LMStudio=>"LMStudio",
            後端種類::DeepSeek=>"DeepSeek",
            後端種類::Coarena=>"Coarena",
            後端種類::通用=>"通用",
        }
    }*/
    pub fn 解析(名: &str) -> Option<Self> {
        match 名.trim().to_ascii_lowercase().as_str() {
            "deepseek" | "ds" | "深度求索" | "深度探索" => Some(Self::DeepSeek),
            "coarena" | "co" | "競技場" => Some(Self::Coarena),
            // 舊版的獨立後端名稱保留著，一律導到通用（實際供應商由 generic_provider 決定）
            "generic" | "通用" | "自訂" | "openrouter" | "or" | "雲端" | "ollama" | "ol"
            | "羊駝" | "lmstudio" | "lm-studio" | "lms" | "lm" => Some(Self::通用),
            _ => None,
        }
    }

    /// 舊版獨立後端名稱 → providers 的鍵。用來把 `後端 ollama` 這種舊用法
    /// 轉成「通用 + providers.ollama」，設定與指令都不會斷。
    pub fn 舊名轉供應商(名: &str) -> Option<&'static str> {
        match 名.trim().to_ascii_lowercase().as_str() {
            "openrouter" | "or" | "雲端" => Some("openrouter"),
            "ollama" | "ol" | "羊駝" => Some("ollama"),
            "lmstudio" | "lm-studio" | "lms" | "lm" => Some("lmstudio"),
            _ => None,
        }
    }

    pub fn 選單() -> &'static str {
        "deepseek | coarena | generic"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum 工具策略 {
    開啟,
    關閉,
    自動,
}

impl 工具策略 {
    pub fn 解析(值: &str) -> Option<Self> {
        match 值.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "true" | "yes" | "開" | "啟" => Some(Self::開啟),
            "off" | "0" | "false" | "no" | "關" | "閉" => Some(Self::關閉),
            "auto" | "自動" => Some(Self::自動),
            _ => None,
        }
    }

}

/// 每個適配器各自持有一份工具設定。
/// `探測結果` 為 None 代表尚未探測或探測失敗，此時退回 `保守值`。
#[derive(Clone, Debug)]
pub struct 工具設定 {
    pub 策略: 工具策略,
    pub 探測結果: Option<bool>,
    pub 保守值: bool,
}

impl 工具設定 {
    pub fn 新建(策略: 工具策略, 保守值: bool) -> Self {
        Self {
            策略,
            探測結果: None,
            保守值,
        }
    }

    pub fn 送出(&self) -> bool {
        match self.策略 {
            工具策略::開啟 => true,
            工具策略::關閉 => false,
            工具策略::自動 => self.探測結果.unwrap_or(self.保守值),
        }
    }

    pub fn 狀態(&self) -> String {
        let 結論 = if self.送出() { "會送 tools" } else { "不送 tools" };
        match self.策略 {
            工具策略::開啟 => format!("on（強制 {}）", 結論),
            工具策略::關閉 => format!("off（強制 {}）", 結論),
            工具策略::自動 => match self.探測結果 {
                Some(支援) => format!(
                    "auto（探測：{} → {}）",
                    if 支援 { "模型支援 tools" } else { "模型不支援 tools" },
                    結論
                ),
                None => format!("auto（尚未探測 → 保守 {}）", 結論),
            },
        }
    }
}

// ====================================================
// 統一介面：所有方法皆為同步、物件安全（即:可放进 Box<dyn Trait>）
// ====================================================

pub trait 後端適配器 {
    /// 後端種類（用來决定工具清單）
    fn 種類(&self) -> 後端種類;
    /// 顯示名稱（通用後端可持有動態名稱，故不綁 'static）
    fn 名稱(&self) -> &str;
    /// 線路格式說明
    fn 格式(&self) -> &'static str;
    /// 完整的 chat completions 端點
    fn 端點(&self) -> &str;
    /// 目前使用的模型識別字
    fn 模型(&self) -> &str;
    /// 執行期覆寫模型（會使能力探測結果失效）
    fn 改模型(&mut self, 模型: String);
    /// HTTP 標頭（含授權）
    fn 標頭(&self) -> 結局<Vec<(&'static str, String)>>;


    fn 工具設定(&self) -> &工具設定;
    fn 工具設定可變(&mut self) -> &mut 工具設定;
    /// (探測用 URL, POST body)；None 代表此後端沒有能力查詢 API
    fn 能力探測(&self) -> Option<(String, Value)>;

    fn 送出工具(&self) -> bool {
        self.工具設定().送出()
    }
    fn 設工具策略(&mut self, 策略: 工具策略) {
        self.工具設定可變().策略 = 策略;
    }

    /// 統一請求 → 該後端的線路格式；預設即標準 OpenAI 格式
    fn 編碼請求(&self, 請求: &對話請求<'_>) -> 結局<Vec<u8>> {
        Ok(serde_json::to_vec(請求)?)
    }

    /// 該後端回覆 → 統一格式；預設直通（零拷貝快徑）
    fn 正規化響應(&self, 原始: Vec<u8>) -> 結局<Vec<u8>> {
        Ok(原始)
    }
}

fn 修剪尾斜線(網址: &str) -> String {
    網址.trim_end_matches('/').to_string()
}

/// Ollama /api/show 回覆是否帶有 tools 能力
fn 解析能力(回覆: &Value) -> bool {
    回覆
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|組| 組.iter().any(|項目| 項目.as_str() == Some("tools")))
        .unwrap_or(false)
}

/// 只在`「auto與尚未探測和後端有探測 API」`時發一次能力查詢。
/// 失敗時保持 None（用保守值），可用 `重探工具能力()` 重試。
pub async fn 預備工具能力(用戶: &Client, 適配器: &mut dyn 後端適配器) {
    if 適配器.工具設定().策略 != 工具策略::自動 || 適配器.工具設定().探測結果.is_some() {
        return;
    }
    let Some((網址, 請求體)) = 適配器.能力探測() else {
        return;
    };

    let 結果: 結局<bool> = async {
        let 回 = 用戶.post(&網址).json(&請求體).send().await?;
        if !回.status().is_success() {
            return Err(format!("HTTP {}", 回.status()).into());
        }
        let 內容: Value = 回.json().await?;
        Ok(解析能力(&內容))
    }
    .await;

    match 結果 {
        Ok(支援) => 適配器.工具設定可變().探測結果 = Some(支援),
        Err(e) => eprintln!(
            "[警告] 無法探測 {} 的工具能力（{}）；改用保守值，可輸入「工具 重探」重試",
            適配器.名稱(),
            e
        ),
    }
}

/// 換模型或後端連線恢復後重新探測
pub async fn 重探工具能力(用戶: &Client, 適配器: &mut dyn 後端適配器) {
    適配器.工具設定可變().探測結果 = None;
    預備工具能力(用戶, 適配器).await;
}

/// 關掉工具時，把請求裡所有工具痕跡清乾淨。
/// content 是否為空（null／空字串／空陣列）。多模態陣列有內容時不算空。
fn 內容為空(訊息: &Value) -> bool {
    match 訊息.get("content") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    }
}

/// 移除 tools 欄位與role=tool 的歷史訊息，以及殘留的 tool_calls / tool_call_id / tool_name。
/// 沒有任何東西需要移除時，交回原始位元組（不重新序列化）。
fn 濾為純文字請求(體: Vec<u8>) -> 結局<Vec<u8>> {
    let mut 根: Value = serde_json::from_slice(&體)?;
    let mut 已變動 = 根
        .as_object_mut()
        .and_then(|物件| 物件.remove("tools"))
        .is_some();

    if let Some(訊息組) = 根.get_mut("messages").and_then(Value::as_array_mut) {
        let 原訊息 = std::mem::take(訊息組);
        for mut 訊息 in 原訊息 {
            if 訊息.get("role").and_then(Value::as_str) == Some("tool") {
                已變動 = true;
                continue;
            }
            if let Some(物件) = 訊息.as_object_mut() {
                for 鍵 in ["tool_calls", "tool_call_id", "tool_name"] {
                    if 物件.remove(鍵).is_some() {
                        已變動 = true;
                    }
                }
            }
            // tool_calls 被清掉後，assistant 可能只剩 content: null。
            // OpenAI 相容 API 會直接回 400：content is required unless the message has tool_calls。
            // 這種「只呼叫工具、沒有說話」的回合，移除 tool_calls 後就沒有意義了，整則丟掉。
            if 訊息.get("role").and_then(Value::as_str) == Some("assistant") && 內容為空(&訊息) {
                已變動 = true;
                continue;
            }
            訊息組.push(訊息);
        }
    }

    if 已變動 {
        Ok(serde_json::to_vec(&根)?)
    } else {
        Ok(體)
    }
}

/// 多模態 content 陣列 -> 純文字（OpenRouter 部分模型會回 [{type:"text",text:...}]）
fn 取出文字(片段組: &Value) -> String {
    片段組.as_array().map(|組| {
            組.iter().fold(String::new(), |mut 累積, 片段| {
                let 型別 = 片段.get("type").and_then(Value::as_str).unwrap_or("text");
                if 型別 == "text" {
                    if let Some(文字) = 片段.get("text").and_then(Value::as_str) {
                        累積.push_str(文字);
                    }
                }
                累積
            })
        })
        .unwrap_or_default()
}

/// 把單一 message 正規化成 main.rs 的 `Message` 可讀的形狀。
/// 回傳 (訊息, 是否變動)；未變動時呼叫端可直接沿用原始 bytes。
fn 正規化訊息(mut 訊息: Value) -> (Value, bool) {
    if !訊息.is_object() {
        return (訊息, false);
    }
    let mut 變動 = false;

    // content: 陣列 → 字串
    if let Some(內容) = 訊息.get("content").cloned() {
        if 內容.is_array() {
            訊息["content"] = Value::String(取出文字(&內容));
            變動 = true;
        }
    }

    // tool_calls: 補 id / type，arguments 物件 → JSON 字串
    if let Some(工具組) = 訊息.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (序, 工具) in 工具組.iter_mut().enumerate() {
            if !工具.is_object() {
                continue;
            }
            if 工具.get("id").map(Value::is_null).unwrap_or(true) {
                工具["id"] = Value::String(format!("call_{}", 序));
                變動 = true;
            }
            if 工具.get("type").map(Value::is_null).unwrap_or(true) {
                工具["type"] = Value::String("function".to_string());
                變動 = true;
            }
            if let Some(函式) = 工具.get_mut("function") {
                if 函式.is_object() {
                    if let Some(參數) = 函式.get("arguments").cloned() {
                        if !參數.is_string() && !參數.is_null() {
                            函式["arguments"] = Value::String(參數.to_string());
                            變動 = true;
                        }
                    }
                }
            }
        }
    }

    (訊息, 變動)
}

/// OpenAI 相容格式的共用正規化（OpenRouter / Ollama / LM Studio 皆行本道）
fn 正規化相容回覆(原始: Vec<u8>, 名稱: &str) -> 結局<Vec<u8>> {
    let 根: Value = match serde_json::from_slice(&原始) {
        Ok(v) => v,
        // 非 JSON（例如反向代理的 HTML 錯誤頁）交給上層印出原始內容更好偵錯
        Err(_) => return Ok(原始),
    };

    if let Some(錯) = 根.get("error") {
        return Err(format!("[{}] 後端回傳錯誤：{}", 名稱, 錯).into());
    }

    let mut 根 = 根;
    let mut 已變動 = false;
    if let Some(選項組) = 根.get_mut("choices").and_then(Value::as_array_mut) {
        for 選項 in 選項組.iter_mut() {
            let Some(訊息) = 選項.get_mut("message") else {
                continue;
            };
            let (新訊息, 變動) = 正規化訊息(訊息.clone());
            if 變動 {
                *訊息 = 新訊息;
                已變動 = true;
            }
        }
    }

    //沒有差異就把原始位元組還回去，後續依舊是零拷貝借用
    if 已變動 {
        Ok(serde_json::to_vec(&根)?)
    } else {
        Ok(原始)
    }
}

// ==================================================================
// DeepSeek — OpenAI 相容 + 服務端工具（網頁搜索）
// ==================================================================

/// 產生帶有當天日期的 latest_reminder 系統訊息。
/// DeepSeek 官方要求：每次請求都要注入，否則模型的「今天」會映射到訓練資料
/// 裡最密集的時間點，搜出一堆歷史新聞（例如 2026 年 2 月）。
/// 格式：年-月-日,星期,地點,介面,語言
pub fn 日期提醒() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    // 用系統時間算本地年月日（不引進 chrono，直接用 days 推算）
    let 秒 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let 天 = 秒.div_euclid(86400) + 4; // Unix 紀元是星期四，東京/台北 +8 小時約落在同一天
    let (年, 月, 日) =  civil_from_days(天);
    let 星期 = ["日", "一", "二", "三", "四", "五", "六"][(天 + 4).rem_euclid(7) as usize];
    format!(
        "{:04}-{:02}-{:02},星期{},本地,桌面程式,中文",
        年, 月, 日, 星期
    )
}

/// Howard Hinnant 的 civil_from_days 演算法：從 Unix days 轉成 (年, 月, 日)
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// 依後端產生工具宣告清單。
/// - Ollama：標準 function 工具，模型回 tool_calls 後由我們自己呼叫
///   ollama.com 的 web_search / web_fetch（需 ollama.api_key）
/// - DeepSeek：服務端工具，宣告 type 即可，搜尋與拼接由雲端完成
/// 工具清單 = 兩條路並存：
///   1. 由模型依問題自己判斷要填哪組參數（所有後端都有）。
///   2. 後端專屬：DeepSeek 另有服務端工具（deepseek_web_search / deepseek_read_url），
///      由雲端自行搜尋並拼接；OpenAI 相容後端不特別加。
pub fn 建立工具清單(種類: 後端種類) -> Vec<Value> {
    // 描述要反映「當下」的執行環境與逾時值，否則模型會誤以為一定有容器隔離、
    // 或以為裝好的套件下次還在。這些都是實際踩過的坑。
    let 熔斷秒數 = 設定值("container", "timeout_secs", "CONTAINER_TIMEOUT_SECS", "30");
    let 環境 = 當前環境();
    let 環境 = 環境.名稱();
    let 是否容器 = 當前環境().有容器();
    let 狀態說明 = if 是否容器 {
        "每次呼叫都是全新容器，只有 /app 的內容會保留；安裝的套件、/tmp 的檔案在下次呼叫就消失，要留的成果請寫進 /app。"
    } else {
        "沒有容器，指令直接在使用者電腦上執行，檔案與套件安裝都會實際留在主機上，請避免污染系統。"
    };
    let bash描述 = format!(
        "執行 Shell 指令。目前環境：{環境}。工作目錄是 /app（等於使用者指定的資料夾），請直接在 /app 下操作，\
         不要再建立以工作目錄名稱命名的子資料夾。單次執行上限 {熔斷秒數} 秒，逾時會強制終止，長時間工作請拆成多次。\
         {狀態說明}可用於編譯、執行測試、查看目錄結構；環境可連外網。{}",
        if 有arduino() && !是否容器 {
            "本機另附 arduino-cli，可直接燒錄 Arduino（Uno 等）板子：先用 `arduino-cli board list` 取得埠號與 FQBN，\
             再 `arduino-cli compile --fqbn <FQBN> <草稿資料夾>` 編譯、\
             `arduino-cli upload -p <埠> --fqbn <FQBN> <草稿資料夾>` 上傳。\
             草稿資料夾要放在工作目錄底下，且資料夾名稱需與 .ino 檔名相同。燒錄需要板子實際插著。"
        } else {
            ""
        }
    );
    let mut 工具集 = vec![
        json!({
            "type": "function",
            "function": {
                "name": "bash",
                "description": bash描述,
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "要執行的 bash 指令，例如 'ls -la' 或 'python3 main.py'"
                        }
                    },
                    "required": ["command"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "讀取容器工作目錄 /app 內的指定檔案。注意 /app 已對應使用者指定的工作目錄，路徑請直接寫相對於 /app 的位置（例如 src/main.rs），不要加上工作目錄名稱或 Windows 磁碟代號。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相對於 /app 的檔案路徑，例如 'src/main.rs'"
                        }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "在容器工作目錄 /app 內建立或覆寫檔案（自動建立子目錄）。注意 /app 已對應使用者指定的工作目錄，path 請直接寫相對於 /app 的位置（例如 src/main.rs 或 Cargo.toml），不要再加工作目錄名稱或 Windows 磁碟代號；寫完不要在回覆中提示使用者自行複製檔案。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "相對於 /app 的檔案路徑"
                        },
                        "content": {
                            "type": "string",
                            "description": "完整的檔案內容"
                        }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "上網搜尋最新技術文件、API 用法或即時資訊。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "搜尋關鍵字" },
                        "max_results": { "type": "integer", "description": "筆數（1~10，預設 5）" }
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "fetch_url",
                "description": "抓取指定網頁或呼叫 HTTP API（GET／POST），回傳去除 HTML 標籤後的純文字或原始 JSON。適合讀取線上題目、技術文件、公開 API。若頁面必須登入或大量依賴 JavaScript 才有內容，可能抓不到，此時改用 bash 執行其他方式。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "完整網址，須以 http:// 或 https:// 開頭" },
                        "method": { "type": "string", "description": "GET 或 POST，預設 GET" },
                        "body": { "type": "string", "description": "POST 的請求內容（JSON 字串或表單字串）" },
                        "content_type": { "type": "string", "description": "POST 的 Content-Type，預設 application/json" }
                    },
                    "required": ["url"]
                }
            }
        }),
    ];
    if 種類 == 後端種類::DeepSeek {
        工具集.push(json!({"type": "deepseek_web_search"}));
        工具集.push(json!({"type": "deepseek_read_url"}));
    }
    工具集
}

pub struct DeepSeek {
    端點: String,
    模型: String,
    金鑰: String,
    工具: 工具設定,
}

impl 後端適配器 for DeepSeek {
    fn 種類(&self) -> 後端種類 { 後端種類::DeepSeek }
    fn 名稱(&self) -> &'static str {
        "DeepSeek (深度求索)"
    }
    fn 格式(&self) -> &'static str {
        "OpenAI 相容 · 服務端工具"
    }
    fn 端點(&self) -> &str {
        &self.端點
    }
    fn 模型(&self) -> &str {
        &self.模型
    }
    fn 改模型(&mut self, 模型: String) {
        self.模型 = 模型;
        self.工具.探測結果 = None;
    }
    fn 標頭(&self) -> 結局<Vec<(&'static str, String)>> {
        if self.金鑰.trim().is_empty() {
            return Err("DeepSeek 尚未設定 API key（config.json 的 deepseek.api_key 或 DEEPSEEK_API_KEY）".into());
        }
        Ok(vec![
            ("Content-Type", "application/json".to_string()),
            ("Authorization", format!("Bearer {}", self.金鑰)),
        ])
    }
    fn 工具設定(&self) -> &工具設定 {
        &self.工具
    }
    fn 工具設定可變(&mut self) -> &mut 工具設定 {
        &mut self.工具
    }
    fn 能力探測(&self) -> Option<(String, Value)> {
        // deepseek-flash 支援工具，不必探測
        None
    }
    fn 編碼請求(&self, 請求: &對話請求<'_>) -> 結局<Vec<u8>> {
        // 深求要求每次請求注入 latest_reminder（當天日期），否則會搜到歷史新聞
        let mut 請求體 = serde_json::to_value(請求)?;
        if let Some(訊息陣列) = 請求體.get_mut("messages").and_then(Value::as_array_mut) {
            訊息陣列.insert(
                0,
                json!({"role": "system", "content": format!("latest_reminder: {}", 日期提醒())}),
            );
        }
        Ok(serde_json::to_vec(&請求體)?)
    }
}

pub struct Coarena {
    端點: String,
    模型: String,
    金鑰: String,
    工具: 工具設定,
}

impl 後端適配器 for Coarena {
    fn 種類(&self) -> 後端種類 { 後端種類::Coarena }
    fn 名稱(&self) -> &'static str {
        "Coarena"
    }
    fn 格式(&self) -> &'static str {
        "OpenAI 相容 · 每日免費額度"
    }
    fn 端點(&self) -> &str {
        &self.端點
    }
    fn 模型(&self) -> &str {
        &self.模型
    }
    fn 改模型(&mut self, 模型: String) {
        self.模型 = 模型;
        self.工具.探測結果 = None;
    }
    fn 標頭(&self) -> 結局<Vec<(&'static str, String)>> {
        if self.金鑰.trim().is_empty() {
            return Err("Coarena 尚未設定 API key（config.json 的 coarena.api_key 或 COARENA_API_KEY）".into());
        }
        Ok(vec![
            ("Content-Type", "application/json".to_string()),
            ("Authorization", format!("Bearer {}", self.金鑰)),
        ])
    }
    fn 工具設定(&self) -> &工具設定 {
        &self.工具
    }
    fn 工具設定可變(&mut self) -> &mut 工具設定 {
        &mut self.工具
    }
    fn 能力探測(&self) -> Option<(String, Value)> {
        None
    }
}

/// 優先順序：後端專屬環境變數 -> 全域環境變數 AI_TOOLS
/// -> config.json 後端欄位 -> config.json 全域欄位 -> auto
fn 讀取策略(節點: &str, 環境鍵: &str) -> 工具策略 {
    let 設定檔值 = 全域設定()
        .pointer(&設定路徑(節點, "tools"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            全域設定()
                .pointer("/tools")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "auto".to_string());

    let 值 = env::var(環境鍵)
        .or_else(|_| env::var("AI_TOOLS"))
        .unwrap_or(設定檔值);

    工具策略::解析(&值).unwrap_or_else(|| {
        eprintln!("[警告] 無效的工具策略 '{}'，改用 auto", 值);
        工具策略::自動
    })
}

/// 通用 OpenAI 相容後端：只要 config 的 providers 提供 base_url + api_key + model 即可用。
/// 支援任何 OpenAI Chat Completions 相容的供應商（Groq、Together、Fireworks、
/// Moonshot、DeepInfra、vLLM、OneAPI、自架 gateway 等）。
pub struct 通用後端 {
    顯示名: String,
    端點: String,
    模型: String,
    金鑰: String,
    工具: 工具設定,
}

impl 後端適配器 for 通用後端 {
    fn 種類(&self) -> 後端種類 { 後端種類::通用 }
    fn 名稱(&self) -> &str { &self.顯示名 }
    fn 格式(&self) -> &'static str { "OpenAI 相容（通用供應商）" }
    fn 端點(&self) -> &str { &self.端點 }
    fn 模型(&self) -> &str { &self.模型 }
    fn 改模型(&mut self, 模型: String) {
        self.模型 = 模型;
        self.工具.探測結果 = None;
    }
    fn 標頭(&self) -> 結局<Vec<(&'static str, String)>> {
        let mut 頭 = vec![("Content-Type", "application/json".to_string())];
        if self.金鑰.trim().is_empty() {
            // 本機服務（Ollama、LM Studio、vLLM…）本來就不驗金鑰，別擋；
            // 雲端供應商沒金鑰一定 401，先在這裡給看得懂的訊息。
            let 本機 = self.端點.contains("localhost")
                || self.端點.contains("127.0.0.1")
                || self.端點.contains("0.0.0.0")
                || self.端點.contains("[::1]");
            if !本機 {
                return Err(format!("{} 尚未設定 API key（config.json 的 providers）", self.顯示名).into());
            }
            return Ok(頭);
        }
        頭.push(("Authorization", format!("Bearer {}", self.金鑰)));
        Ok(頭)
    }
    fn 工具設定(&self) -> &工具設定 { &self.工具 }
    fn 工具設定可變(&mut self) -> &mut 工具設定 { &mut self.工具 }
    fn 能力探測(&self) -> Option<(String, Value)> {
        // 相容 API 沒有統一的能力查詢端點：`/models` 只列模型（而且多半只吃 GET），
        // 硬探只會拿到 405 並印一堆警告。這裡直接不探測，一律用保守值（送出 tools），
        // 模型不支援時再把工具切 off。
        None
    }
    fn 正規化響應(&self, 原始: Vec<u8>) -> 結局<Vec<u8>> {
        // 各家相容 API 的細節不一致：content 可能是字串或 [{type:"text",text:…}] 陣列、
        // 錯誤欄位位置也不同。不統一成正規形狀，Message 的反序列化會直接失敗。
        正規化相容回覆(原始, &self.顯示名)
    }
}

/// 從 config 的 providers 物件取出指定供應商，組裝通用後端。
/// providers 格式：
/// "providers": {
///   "groq": { "base_url": "https://api.groq.com/openai/v1", "api_key": "gsk_...", "model": "llama-3.3-70b" }
/// }
pub fn 建立通用後端(供應商: &str) -> 結局<Box<dyn 後端適配器>> {
    // 重讀 config.json，確保 GUI 剛新增／切換的供應商立即可用
    let 最新: Value = std::fs::read_to_string(設定檔位置())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| 全域設定().clone());
    let 節點 = 最新
        .pointer(&format!("/providers/{}", 供應商))
        .ok_or_else(|| format!("config.json 的 providers 找不到供應商 '{}'", 供應商))?;
    let 讀 = |鍵: &str| 節點.get(鍵).and_then(Value::as_str).map(str::to_string).unwrap_or_default();
    let 基底 = 修剪尾斜線(&讀("base_url"));
    let 模型 = 讀("model");
    if 基底.is_empty() {
        return Err(format!("供應商 '{}' 缺少 base_url", 供應商).into());
    }
    if 模型.is_empty() {
        return Err(format!("供應商 '{}' 缺少 model", 供應商).into());
    }
    Ok(Box::new(通用後端 {
        顯示名: 節點.get("name").and_then(Value::as_str).unwrap_or(供應商).to_string(),
        端點: format!("{}/chat/completions", 基底),
        模型,
        金鑰: 讀("api_key"),
        工具: 工具設定::新建(
            讀取策略(&format!("providers.{}", 供應商), "GENERIC_TOOLS"),
            true,
        ),
    }))
}

/// 列出 config 中所有已設定的通用供應商名稱（供 CLI／GUI 選單用）
/// 供應商下拉用：(鍵, 顯示名)。顯示名取自 providers.<鍵>.name，缺省則用鍵本身
pub fn 通用供應商選項() -> Vec<(String, String)> {
    let 最新: Value = std::fs::read_to_string(設定檔位置())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| 全域設定().clone());
    let mut 清單: Vec<(String, String)> = 最新
        .pointer("/providers")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(鍵, 節點)| {
                    let 名 = 節點
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(鍵);
                    (鍵.clone(), 名.to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    清單.sort_by(|a, b| a.0.cmp(&b.0));
    清單
}

pub fn 通用供應商清單() -> Vec<String> {
    std::fs::read_to_string(設定檔位置()).ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or_else(|| 全域設定().clone())
        .pointer("/providers")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

pub fn 建立適配器(種類: 後端種類) -> 結局<Box<dyn 後端適配器>> {
    match 種類 {
        後端種類::DeepSeek => {
            let 基底 = 修剪尾斜線(&設定值(
                "deepseek",
                "base_url",
                "DEEPSEEK_BASE_URL",
                "https://api.deepseek.com/v1",
            ));
            Ok(Box::new(DeepSeek {
                端點: format!("{}/chat/completions", 基底),
                模型: 設定值("deepseek", "model", "DEEPSEEK_MODEL", "deepseek-flash"),
                金鑰: 設定值("deepseek", "api_key", "DEEPSEEK_API_KEY", ""),
                // deepseek-flash 支援服務端工具，保守值給 true
                工具: 工具設定::新建(讀取策略("deepseek", "DEEPSEEK_TOOLS"), true),
            }))
        }
        後端種類::Coarena => {
            let 基底 = 修剪尾斜線(&設定值(
                "coarena",
                "base_url",
                "COARENA_BASE_URL",
                "https://coarena.ai/v1",
            ));
            Ok(Box::new(Coarena {
                端點: format!("{}/chat/completions", 基底),
                模型: 設定值("coarena", "model", "COARENA_MODEL", "gpt-6-2-astra"),
                金鑰: 設定值("coarena", "api_key", "COARENA_API_KEY", ""),
                工具: 工具設定::新建(讀取策略("coarena", "COARENA_TOOLS"), true),
            }))
        }
        後端種類::通用 => {
            // 通用後端可能剛被 GUI 切換過，直接重讀 config.json 避免 OnceLock 快取舊值。
            // 注意這裡要「解析後取欄位」——曾經誤把整份檔案內容當成供應商名稱，
            // 結果錯誤訊息裡印出一整份 config.json（含金鑰）。
            let 最新: Value = std::fs::read_to_string(設定檔位置())
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_else(|| 全域設定().clone());
            let 供應商 = 最新
                .get("generic_provider")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| env::var("GENERIC_PROVIDER").ok())
                .unwrap_or_default();
            if 供應商.trim().is_empty() {
                return Err("通用後端未指定供應商（config.json 的 generic_provider 或 GENERIC_PROVIDER）".into());
            }
            建立通用後端(供應商.trim())
        }
    }
}

/// 舊版把 openrouter／ollama／lmstudio 當成獨立後端，各自有頂層設定節點。
/// 現在它們都走通用後端（providers），啟動時把舊設定搬過去，
/// 免得升級後使用者發現「後端不見了、金鑰要重填」。
///
/// 只補不覆蓋：providers 裡已經有同名供應商就跳過，可重複執行。
pub fn 遷移舊後端() {
    let Ok(文字) = std::fs::read_to_string(設定檔位置()) else {
        return;
    };
    let Ok(mut 設定) = serde_json::from_str::<Value>(&文字) else {
        return;
    };
    if !設定.is_object() {
        return;
    }

    let mut 有變動 = false;
    // (舊節點, 供應商鍵, 顯示名, 沒有 host/base_url 時的預設)
    let 對照 = [
        ("openrouter", "openrouter", "OpenRouter", "https://openrouter.ai/api/v1"),
        ("ollama", "ollama", "Ollama", "http://localhost:11434/v1"),
        ("lmstudio", "lmstudio", "LM Studio", "http://localhost:1234/v1"),
    ];
    for (舊節點, 鍵, 顯示名, 預設基底) in 對照 {
        let Some(舊) = 設定.get(舊節點).cloned() else {
            continue;
        };
        if 設定.pointer(&format!("/providers/{}", 鍵)).is_some() {
            continue;
        }
        let 取 = |k: &str| 舊.get(k).and_then(Value::as_str).map(str::to_string);
        // 舊的 ollama／lmstudio 用 host，通用的格式要 base_url，補上 /v1
        let 基底 = 取("base_url").unwrap_or_else(|| {
            取("host")
                .map(|h| format!("{}/v1", 修剪尾斜線(&h)))
                .unwrap_or_else(|| 預設基底.to_string())
        });
        if 設定.get("providers").map(|p| !p.is_object()).unwrap_or(true) {
            設定["providers"] = json!({});
        }
        設定["providers"][鍵] = json!({
            "name": 顯示名,
            "base_url": 基底,
            "api_key": 取("api_key").unwrap_or_default(),
            "model": 取("model").unwrap_or_default(),
            "tools": "on",
        });
        有變動 = true;
    }

    // backend 還停在舊名字就改寫成 generic，並指定對應供應商
    if let Some(舊名) = 設定.get("backend").and_then(Value::as_str) {
        if let Some(鍵) = 後端種類::舊名轉供應商(舊名) {
            設定["backend"] = json!("generic");
            設定["generic_provider"] = json!(鍵);
            有變動 = true;
        }
    }

    if 有變動 {
        let _ = std::fs::write(
            設定檔位置(),
            serde_json::to_string_pretty(&設定).unwrap_or_default(),
        );
    }
}

/// 呼叫 Ollama 官方網頁搜索 API（雲端服務，需 Ollama 帳號 API key）。
/// 回傳格式化後的文字，方便直接塞進 role=tool 訊息。
/// 統一的工具執行入口：GUI 與 CLI 共用。
/// name 是工具名稱，arguments 是模型給的 JSON 字串。
/// 移除 HTML 註解。註解常夾帶大段說明文字，不先去掉會被誤當成內文。
fn 去除註解(html: &str) -> String {
    let mut 出 = String::with_capacity(html.len());
    let mut 剩 = html;
    while let Some(起) = 剩.find("<!--") {
        出.push_str(&剩[..起]);
        match 剩[起..].find("-->") {
            Some(相對) => 剩 = &剩[起 + 相對 + 3..],
            None => {
                剩 = "";
                break;
            }
        }
    }
    出.push_str(剩);
    出
}

/// 把 HTML 粗轉為純文字：丟掉註解、script/style、標籤與多餘空白，只留可讀內容。
/// 目的不是完整解析，而是讓模型用少量 token 看懂頁面。
fn html轉文字(html: &str) -> String {
    let 無註解 = 去除註解(html);
    let 無腳本 = 移除區塊(&無註解, "<script", "</script>");
    let 無樣式 = 移除區塊(&無腳本, "<style", "</style>");
    let html = 無樣式.as_str();

    let mut 粗 = String::with_capacity(html.len() / 2);
    let mut 在標籤 = false;
    let mut 名 = String::new();
    for c in html.chars() {
        match c {
            '<' => {
                在標籤 = true;
                名.clear();
            }
            '>' => {
                在標籤 = false;
                let 標籤 = 名
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    標籤.as_str(),
                    "p" | "div" | "br" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "section" | "article"
                ) {
                    粗.push('\n');
                } else {
                    粗.push(' ');
                }
            }
            _ => {
                if 在標籤 {
                    名.push(c);
                } else {
                    粗.push(c);
                }
            }
        }
    }

    let 解實體 = 粗
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&mdash;", "—")
        .replace("&hellip;", "…");

    // 收斂空白：一整段空白只要含換行就壓成一個換行，否則壓成一個空格；
    // 開頭的空白直接丟掉（骨架屏常留下一堆空區塊，會把真正的內容推到很後面）。
    let mut 結果 = String::with_capacity(解實體.len());
    let mut 待決 = String::new();
    for c in 解實體.chars() {
        if c.is_whitespace() {
            待決.push(c);
            continue;
        }
        if !結果.is_empty() {
            if 待決.contains('\n') {
                結果.push('\n');
            } else if !待決.is_empty() {
                結果.push(' ');
            }
        }
        待決.clear();
        結果.push(c);
    }
    結果.trim().to_string()
}

/// 移除成對的區塊（script／style）。用 ASCII 小寫副本找位置，
/// 因為 to_ascii_lowercase 不改變位元組長度，索引可直接對應原文。
fn 移除區塊(html: &str, 開頭: &str, 結尾: &str) -> String {
    let 小寫 = html.to_ascii_lowercase();
    let mut 出 = String::with_capacity(html.len());
    let mut 位置 = 0usize;
    while let Some(相對) = 小寫[位置..].find(開頭) {
        let 起 = 位置 + 相對;
        出.push_str(&html[位置..起]);
        match 小寫[起..].find(結尾) {
            Some(結尾相對) => 位置 = 起 + 結尾相對 + 結尾.len(),
            None => {
                位置 = html.len();
                break;
            }
        }
    }
    出.push_str(&html[位置..]);
    出
}

/// 抓取網頁／呼叫 API。限制只在 http(s)、單次上限約 1.5 MB、輸出截斷 6000 字，
/// 避免模型一次吃進整份網頁把上下文撐爆。
async fn 抓取網頁(
    用戶: &Client,
    網址: &str,
    方法: &str,
    body: Option<&str>,
    類型: &str,
) -> Result<String, String> {
    if !(網址.starts_with("http://") || 網址.starts_with("https://")) {
        return Err("只支援 http:// 或 https:// 開頭的網址".to_string());
    }
    let mut 請求 = if 方法 == "POST" {
        用戶.post(網址)
    } else {
        用戶.get(網址)
    };
    請求 = 請求
        .header("user-agent", "Mozilla/5.0 (compatible; coding_tools/1.2)")
        .timeout(Duration::from_secs(20));
    if 方法 == "POST" {
        if let Some(體) = body {
            請求 = 請求.header("content-type", 類型).body(體.to_string());
        }
    }

    let 回應 = 請求.send().await.map_err(|e| format!("連線失敗：{}", e))?;
    let 狀態 = 回應.status();
    let 型別 = 回應
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let 位元 = 回應
        .bytes()
        .await
        .map_err(|e| format!("讀取內容失敗：{}", e))?;
    let 上限 = 位元.len().min(1_500_000);
    let 原文 = String::from_utf8_lossy(&位元[..上限]).to_string();

    let 開頭 = 原文.trim_start();
    let 內文 = if 型別.contains("json") || 開頭.starts_with('{') || 開頭.starts_with('[') {
        原文
    } else if 型別.contains("html") || 原文.contains("<html") {
        html轉文字(&原文)
    } else {
        原文
    };

    let 總長 = 內文.chars().count();
    let 截斷 = if 總長 > 6000 {
        let 前: String = 內文.chars().take(6000).collect();
        format!("{}\n\n[…已截斷，共 {} 字元]", 前, 總長)
    } else {
        內文
    };
    Ok(format!(
        "HTTP {} · {}\n{}",
        狀態.as_u16(),
        if 型別.is_empty() { "未知型別" } else { &型別 },
        截斷
    ))
}

/// 環境自我診斷：把「目前模式、各路徑寫法、實際會執行的指令、/app 內容」一次印出來。
/// 換電腦或換模式出問題時，先跑這個就能看出是哪一段斷掉。
pub async fn 診斷報告() -> String {
    let 模式 = 當前環境().名稱();
    let 原始 = 證據路徑現值();
    let 覆寫 = 證據覆寫
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| "（無，讀 config.json／環境變數）".to_string());
    let win = 轉為windows路徑(&原始);
    let wsl = 轉為wsl路徑(&原始);
    let gitbash = 轉為gitbash路徑(&原始);
    let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
    let 熔斷 = 設定值("container", "timeout_secs", "CONTAINER_TIMEOUT_SECS", "30");

    let mut 報 = String::new();
    報.push_str(&format!("模式：{}\n", 模式));
    報.push_str(&format!("工作目錄原始值：{}\n", 原始));
    報.push_str(&format!("執行期覆寫：{}\n", 覆寫));
    報.push_str(&format!("Windows 寫法：{}（本機存在：{}）\n", win, std::path::Path::new(&win).is_dir()));
    報.push_str(&format!("WSL 寫法：{}\n", wsl));
    報.push_str(&format!("Git Bash 寫法：{}\n", gitbash));
    報.push_str(&format!("容器內掛載點：/app　逾時：{} 秒　WSL 發行版：{}\n", 熔斷, distro));
    報.push_str(&format!(
        "podman 路徑：{}\n",
        match 找podman() {
            Some(路) => 路.to_string(),
            None => "找不到（Windows 模式無法使用容器）".to_string(),
        }
    ));
    報.push_str(&format!(
        "Git Bash 偵測：{}\n",
        match 找bash() {
            Some(路) => format!(
                "找到（{}）{}",
                路,
                if 是可攜bash() { "　← 內建可攜版" } else { "" }
            ),
            None => "找不到（Windows 無 Podman 模式會無法執行）".to_string(),
        }
    ));
    報.push_str("\n--- 實際執行 pwd 與 ls /app ---\n");
    let 映像 = 選映像("");
    報.push_str(&format!("使用映像：{}\n", 映像));
    let 結果 = 容器執事(
        證據路徑現值().as_str(),
        &映像,
        "pwd; echo '--- /app 內容 ---'; ls -la /app 2>&1 | head -20",
        true,
    )
    .await;
    報.push_str(結果.trim());
    報
}

/// 工作目錄不存在時回傳統一訊息。原生檔案 API 與容器兩條路都會用到。
fn 工作目錄錯誤(證據路徑: &str) -> Option<String> {
    if 證據路徑.trim().is_empty() {
        return None;
    }
    let 本機 = 轉為windows路徑(證據路徑);
    if std::path::Path::new(&本機).is_dir() {
        return None;
    }
    // 發行包的預設目錄在使用者機器上通常還不存在，直接建出來，
    // 讓解壓後第一次執行就能用；建不出來（磁碟不存在／無權限）才報錯。
    if std::fs::create_dir_all(&本機).is_ok() && std::path::Path::new(&本機).is_dir() {
        return None;
    }
    Some(format!(
        "[錯誤] 工作目錄不存在：{}\n\
         請用工具列的「工作目錄」按鈕選擇既有資料夾，或先建立它再重試。",
        本機
    ))
}

/// 把位元組解成文字。順序：BOM → UTF-8 → GB18030。
/// Arduino IDE 在中文 Windows 上常把 .ino 存成 ANSI（GBK），
/// 直接 from_utf8_lossy 只會得到一堆「�」，模型於是說「讀不到」。
fn 解碼文字(位元: &[u8]) -> (String, &'static str) {
    // UTF-8 BOM
    if 位元.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return (String::from_utf8_lossy(&位元[3..]).to_string(), "UTF-8 BOM");
    }
    // UTF-16 LE / BE BOM
    if 位元.starts_with(&[0xFF, 0xFE]) {
        let (文, _, _) = encoding_rs::UTF_16LE.decode(&位元[2..]);
        return (文.into_owned(), "UTF-16LE");
    }
    if 位元.starts_with(&[0xFE, 0xFF]) {
        let (文, _, _) = encoding_rs::UTF_16BE.decode(&位元[2..]);
        return (文.into_owned(), "UTF-16BE");
    }
    // 純 ASCII／合法 UTF-8
    if let Ok(文) = std::str::from_utf8(位元) {
        return (文.to_string(), "UTF-8");
    }
    // 退而求其次：GB18030（GBK 的超集，涵蓋簡繁與常見 ANSI 中文）
    let (文, _, 有錯) = encoding_rs::GB18030.decode(位元);
    if !有錯 {
        return (文.into_owned(), "GB18030");
    }
    (String::from_utf8_lossy(位元).to_string(), "未知（含無效位元組）")
}

/// 無容器模式（WSL 無 Podman／Windows Git Bash）直接用 Rust 檔案 API，
/// 不經過 shell：沒有引號、編碼、路徑翻譯問題，也不依賴 Git Bash 是否安裝。
fn 直接讀檔(根: &str, 相對: &str) -> String {
    let 目標 = std::path::Path::new(根).join(相對);
    match std::fs::read(&目標) {
        Ok(位元) => {
            let (文, 編碼) = 解碼文字(&位元);
            if 編碼.starts_with("未知") {
                format!(
                    "[read_file] {}（{}）\n{}",
                    相對, 編碼, 文
                )
            } else {
                文
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 只說「不存在」對模型毫無幫助，順便把同目錄有哪些檔案告訴它
            let 目錄 = std::path::Path::new(根).join(
                std::path::Path::new(相對).parent().unwrap_or(std::path::Path::new("")),
            );
            let mut 清單: Vec<String> = std::fs::read_dir(&目錄)
                .map(|讀| {
                    讀.filter_map(|e| e.ok())
                        .map(|e| {
                            let 名 = e.file_name().to_string_lossy().to_string();
                            if e.path().is_dir() { format!("{}/", 名) } else { 名 }
                        })
                        .collect()
                })
                .unwrap_or_default();
            清單.sort();
            清單.truncate(30);
            let 提示 = if 清單.is_empty() {
                format!("（目錄 {} 不存在或為空）", 目錄.display())
            } else {
                format!("同目錄現有檔案：{}", 清單.join("、"))
            };
            format!("[read_file] 檔案不存在: {}\n{}", 相對, 提示)
        }
        Err(e) => format!("[read_file] 讀取失敗（{}）：{}", e, 目標.display()),
    }
}

fn 直接寫檔(根: &str, 相對: &str, 內容: &str) -> String {
    let 目標 = std::path::Path::new(根).join(相對);
    if let Some(父) = 目標.parent() {
        if let Err(e) = std::fs::create_dir_all(父) {
            return format!("[write_file] 建立目錄失敗（{}）：{}", e, 父.display());
        }
    }
    match std::fs::write(&目標, 內容.as_bytes()) {
        Ok(_) => format!("[write_file] 已寫入: {}", 相對),
        Err(e) => format!("[write_file] 寫入失敗（{}）：{}", e, 目標.display()),
    }
}

pub async fn 執行工具(用戶: &Client, 名稱: &str, 參數文字: &str, 證據路徑: &str) -> String {
    let 參數: Value = serde_json::from_str(參數文字).unwrap_or(json!({}));
    // read_file／write_file 在無容器模式走原生檔案 API，不經過 容器執事，
    // 所以這裡也要先驗一次工作目錄。
    if matches!(名稱, "read_file" | "write_file" | "bash") {
        if let Some(錯誤) = 工作目錄錯誤(證據路徑) {
            return 錯誤;
        }
    }
    match 名稱 {
        "bash" => {
            let 指令 = 參數["command"].as_str().unwrap_or("");
            if 指令.trim().is_empty() {
                return "[bash] 未提供 command".to_string();
            }
            if let Err(訊息) = 檢查危險指令(指令) {
                return 訊息.to_string();
            }
            let 映像 = 選映像(指令);
            容器執事(證據路徑, &映像, 指令, true).await
        }
        "read_file" => {
            let 路徑 = 參數["path"].as_str().unwrap_or("");
            if 路徑.trim().is_empty() {
                return "[read_file] 未提供 path".to_string();
            }
            if let Err(訊息) = 檢查路徑穿越(路徑) {
                return 訊息.to_string();
            }
            let 路徑 = 淨化容器路徑(路徑, 證據路徑);
            if !環境狀態().1 {
                return 直接讀檔(&轉為windows路徑(證據路徑), &路徑);
            }
            let 密文 = general_purpose::STANDARD.encode(&路徑);
            // 容器內沒有 Rust 的編碼偵測，改用 iconv 判斷：UTF-8 通過就照印，
            // 否則當成 GB18030（Arduino 在中文 Windows 的預設存檔編碼）。
            // 找不到檔案時順便列出同目錄內容，模型才有辦法自己改對路徑。
            let 指令 = format!(
                "p=$(echo '{密文}' | base64 -d)\n\
                 if [ -f \"/app/$p\" ]; then\n\
                 \x20 if iconv -f UTF-8 -t UTF-8 \"/app/$p\" >/dev/null 2>&1; then cat \"/app/$p\";\n\
                 \x20 elif command -v iconv >/dev/null 2>&1; then printf '[read_file] 非 UTF-8，已用 GB18030 轉換\\n'; iconv -f GB18030 -t UTF-8 \"/app/$p\";\n\
                 \x20 else cat \"/app/$p\"; fi\n\
                 else\n\
                 \x20 printf '[read_file] 檔案不存在: %s\\n' \"$p\"\n\
                 \x20 d=$(dirname \"$p\")\n\
                 \x20 printf '同目錄現有檔案：'\n\
                 \x20 ls -1 \"/app/$d\" 2>/dev/null | head -30 | tr '\\n' '、'\n\
                 \x20 printf '\\n'\n\
                 fi"
            );
            容器執事(證據路徑, &選映像(""), &指令, false).await
        }
        "write_file" => {
            let 路徑 = 參數["path"].as_str().unwrap_or("");
            let 內容 = 參數["content"].as_str().unwrap_or("");
            if 路徑.trim().is_empty() {
                return "[write_file] 未提供 path".to_string();
            }
            if let Err(訊息) = 檢查路徑穿越(路徑) {
                return 訊息.to_string();
            }
            let 路徑 = 淨化容器路徑(路徑, 證據路徑);
            if !環境狀態().1 {
                return 直接寫檔(&轉為windows路徑(證據路徑), &路徑, 內容);
            }
            let 路徑密文 = general_purpose::STANDARD.encode(&路徑);
            let 內容密文 = general_purpose::STANDARD.encode(內容);
            let 指令 = format!(
                "p=$(echo '{}' | base64 -d); mkdir -p \"/app/$(dirname \"$p\")\" && echo '{}' | base64 -d > \"/app/$p\" && echo '[write_file] 已寫入: '\"$p\"",
                路徑密文, 內容密文
            );
            容器執事(證據路徑, &選映像(""), &指令, true).await
        }
        "fetch_url" => {
            let 網址 = 參數["url"].as_str().unwrap_or("").trim();
            if 網址.is_empty() {
                return "[fetch_url] 未提供 url".to_string();
            }
            let 方法 = 參數["method"].as_str().unwrap_or("GET").to_uppercase();
            let 內容 = 參數["body"].as_str();
            let 類型 = 參數["content_type"].as_str().unwrap_or("application/json");
            match 抓取網頁(用戶, 網址, &方法, 內容, 類型).await {
                Ok(文) => 文,
                Err(e) => format!("[fetch_url 失敗] {}", e),
            }
        }
        "web_search" => {
            let 查詢 = 參數["query"].as_str().unwrap_or("");
            let 筆數 = 參數["max_results"].as_u64().unwrap_or(5) as u32;
            if 查詢.trim().is_empty() {
                return "[web_search] 未提供 query".to_string();
            }
            match 執行網頁搜索(用戶, 查詢, 筆數).await {
                Ok(文) => format!("搜索結果：\n{}", 文),
                Err(e) => format!("[搜索失敗] {}", e),
            }
        }
        _ => format!("[未知工具] {}", 名稱),
    }
}

fn 檢查路徑穿越(路徑: &str) -> 結局<()> {
    let p = 路徑.replace('\\', "/");
    let 段: Vec<&str> = p.split('/').collect();
    if 段.iter().any(|s| *s == "..") {
        攔截次數.fetch_add(1, Ordering::Relaxed);
        return Err(format!("[阻斷] 路徑穿越：{}", 路徑).into());
    }
    if p.contains("/etc/shadow") || p.contains("/etc/passwd") {
        攔截次數.fetch_add(1, Ordering::Relaxed);
        return Err(format!("[阻斷] 敏感系統檔案：{}", 路徑).into());
    }
    Ok(())
}

fn 檢查危險指令(指令: &str) -> 結局<()> {
    let 低 = 指令.to_ascii_lowercase();
    let 黑名單 = [
        ("rm -rf /", "刪除根目錄"),
        ("rm -fr /", "刪除根目錄"),
        ("rm -rf /*", "刪除根目錄"),
        ("mkfs", "格式化磁碟"),
        ("dd if=", "磁碟寫入"),
        ("/etc/shadow", "讀取密碼檔"),
        (":(){ :|:& };:", "Fork 炸彈"),
        ("chmod 777 /", "根目錄權限"),
        ("shutdown", "關閉系統"),
        ("reboot", "重啟系統"),
    ];
    for (關鍵, 理由) in 黑名單 {
        if 低.contains(關鍵) {
            攔截次數.fetch_add(1, Ordering::Relaxed);
            return Err(format!("[攔截] 高風險指令（{}）：{}", 理由, 關鍵).into());
        }
    }
    Ok(())
}

/// Windows 路徑 → WSL 路徑：C:/善 → /mnt/c/善
/// 淨化模型給的路徑：去掉 Windows 碟符、/app/ 前綴、重複的工作目錄名，
/// 避免寫到 /app/善/ 這種多一層的位置。
fn 淨化容器路徑(路徑: &str, 證據路徑: &str) -> String {
    let mut p = 路徑.replace('\\', "/").trim().to_string();

    // 1. 去掉 Windows 碟符前綴：C:/善/src → /善/src
    if p.len() >= 2 && p.as_bytes()[1] == b':' {
        p = p[2..].to_string();
    }

    // 1.5 去掉 WSL 的 /mnt/c 前綴，讓 Windows 模式也能吃 WSL 寫法的絕對路徑
    {
        let 去斜 = p.trim_start_matches('/');
        if let Some(餘) = 去斜.strip_prefix("mnt/") {
            let 字元: Vec<char> = 餘.chars().collect();
            if 字元.len() >= 2 && 字元[0].is_ascii_alphabetic() && 字元[1] == '/' {
                p = 字元[2..].iter().collect();
            }
        }
    }

    // 2. 去掉容器掛載點前綴：/app/善/x 或 app/善/x → 善/x
    let p2 = p.trim_start_matches('/');
    if p2 == "app" {
        p.clear();
    } else if let Some(餘) = p2.strip_prefix("app/") {
        p = 餘.to_string();
    } else {
        p = p2.to_string();
    }

    // 3. 若路徑其實是「工作目錄的絕對路徑」，把共同前綴整段吃掉。
    //    模型很常直接複製絕對路徑，例如工作目錄是 C:/work/sk，
    //    它卻給 C:/work/sk/Blink.ino；不處理就會被拼成 C:/work/sk/work/sk/Blink.ino。
    let mut 根 = 證據路徑.replace('\\', "/");
    if 根.len() >= 2 && 根.as_bytes()[1] == b':' {
        根 = 根[2..].to_string();
    }
    let 根段: Vec<String> = 根
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let 目標段: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    if !根段.is_empty() && 目標段.len() >= 根段.len() {
        let 全部相符 = 根段
            .iter()
            .zip(目標段.iter())
            .all(|(期望, 實際)| 期望.eq_ignore_ascii_case(實際));
        if 全部相符 {
            return 目標段[根段.len()..].join("/");
        }
    }

    // 4. 去掉重複的工作目錄名：善/src → src
    let 證據正規 = 證據路徑.replace('\\', "/");
    let 目錄名 = 證據正規.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if !目錄名.is_empty() {
        let 前綴 = format!("{}/", 目錄名);
        if p == 目錄名 {
            p.clear();
        } else if p.starts_with(&前綴) {
            p = p[前綴.len()..].to_string();
        }
    }

    p.trim_start_matches('/').to_string()
}

fn 轉為wsl路徑(路徑: &str) -> String {
    let p = 路徑.replace('\\', "/");
    if p.len() >= 2 && p.as_bytes()[1] == b':' {
        let 碟 = p.as_bytes()[0].to_ascii_lowercase() as char;
        return format!("/mnt/{}{}", 碟, &p[2..]);
    }
    p
}

/// 反向轉換：/mnt/c/善 → C:/善。config 可能存著 WSL 路徑，
/// 切到 Windows 模式時若不轉換，掛載來源在 Windows 上並不存在。
fn 轉為windows路徑(路徑: &str) -> String {
    let p = 路徑.replace('\\', "/");
    if p.len() >= 6 {
        let 小寫 = p.to_ascii_lowercase();
        if let Some(餘) = 小寫.strip_prefix("/mnt/") {
            let 位元 = 餘.as_bytes();
            if 位元.len() == 1 && 位元[0].is_ascii_alphabetic() {
                return format!("{}:/", (位元[0] as char).to_ascii_uppercase());
            }
            if 位元.len() > 1 && 位元[1] == b'/' && 位元[0].is_ascii_alphabetic() {
                let 碟 = (位元[0] as char).to_ascii_uppercase();
                return format!("{}:{}", 碟, &p[6..]);
            }
        }
    }
    p
}

/// Windows 無 Podman 模式沒有容器，容器內的 /app 不存在，
/// 需改用 Git Bash 的路徑寫法（C:/善 → /c/善）。
fn 轉為gitbash路徑(路徑: &str) -> String {
    let p = 轉為windows路徑(路徑);
    if p.len() >= 2 && p.as_bytes()[1] == b':' {
        let 碟 = p.as_bytes()[0].to_ascii_lowercase() as char;
        return format!("/{}{}", 碟, &p[2..]);
    }
    p
}

/// 把工具指令中的 /app 換成實際根目錄。只認 /app 後接邊界字元，
/// 避免把 /application 這類字串誤改。
fn 取代掛載點(指令: &str, 根: &str) -> String {
    if 根 == "/app" {
        return 指令.to_string();
    }
    let mut 出 = String::with_capacity(指令.len());
    let mut 剩 = 指令;
    while let Some(位置) = 剩.find("/app") {
        let 後續 = &剩[位置 + 4..];
        let 是邊界 = 後續
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric() && c != '_')
            .unwrap_or(true);
        出.push_str(&剩[..位置]);
        if 是邊界 {
            出.push_str(根);
        } else {
            出.push_str("/app");
        }
        剩 = 後續;
    }
    出.push_str(剩);
    出
}

/// 尋找可用的 bash（Git Bash）。學校電腦沒有 WSL／Podman 時，
/// 工具指令仍是 bash 語法，必須靠 Git Bash 才跑得動。
/// 找 bash。順序：
///   1. `GIT_BASH` 環境變數（使用者明確指定，優先尊重）
///   2. exe 旁的可攜版 `gitbash\usr\bin\bash.exe`（整合包用，下載即用）
///   3. 系統安裝的 Git for Windows
///   4. PATH 上的 bash
fn 找bash() -> Option<&'static str> {
    static 快取: OnceLock<Option<String>> = OnceLock::new();
    快取
        .get_or_init(|| {
            if let Ok(自訂) = env::var("GIT_BASH") {
                if std::path::Path::new(&自訂).is_file() {
                    return Some(自訂);
                }
            }
            // 可攜版：exe 同層的 gitbash\ 或 git\
            if let Ok(執行檔) = std::env::current_exe() {
                if let Some(目錄) = 執行檔.parent() {
                    for 子 in ["gitbash", "git"] {
                        for 位置 in ["usr/bin/bash.exe", "bin/bash.exe"] {
                            let 候選 = 目錄.join(子).join(位置);
                            if 候選.is_file() {
                                return Some(候選.to_string_lossy().to_string());
                            }
                        }
                    }
                }
            }
            for 候選 in [
                r"C:\Program Files\Git\bin\bash.exe",
                r"C:\Program Files (x86)\Git\bin\bash.exe",
                r"C:\Program Files\Git\usr\bin\bash.exe",
            ] {
                if std::path::Path::new(候選).is_file() {
                    return Some(候選.to_string());
                }
            }
            let 可用 = std::process::Command::new("bash")
                .args(["-c", "exit 0"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            可用.then(|| "bash".to_string())
        })
        .as_deref()
}

/// bash 所在目錄。啟動時要把它補進 PATH，否則可攜版找不到同層的 ls／cat／grep
/// （MSYS2 的 bash 用 `bash -s` 非互動啟動時不會讀 /etc/profile，PATH 完全靠繼承）。
fn bash所在目錄() -> Option<String> {
    let 路徑 = 找bash()?;
    std::path::Path::new(路徑)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().to_string())
}

/// exe 旁的 `tools\`。目前只放 arduino-cli，之後要加別的命令列工具也放這裡。
fn 工具目錄() -> Option<std::path::PathBuf> {
    let 執行檔 = std::env::current_exe().ok()?;
    let 目錄 = 執行檔.parent()?.join("tools");
    目錄.is_dir().then_some(目錄)
}

/// 整合包有沒有附 arduino-cli
fn 有arduino() -> bool {
    工具目錄()
        .map(|d| d.join("arduino-cli.exe").is_file())
        .unwrap_or(false)
}

/// 是否是 exe 旁帶進來的可攜版（診斷報告用）
fn 是可攜bash() -> bool {
    match (找bash(), std::env::current_exe()) {
        (Some(bash), Ok(執行檔)) => match (std::path::Path::new(bash).parent(), 執行檔.parent()) {
            (Some(b), Some(目錄)) => b.starts_with(目錄),
            _ => false,
        },
        _ => false,
    }
}

/// 掛載後綴判斷：由工具的「宣告意圖」決定，不猜測指令內容。
/// - read_file 語意上純讀 → :ro（OS 層強制唯讀，即使 prompt injection 也寫不進去）
/// - write_file / bash 語意上需要寫入 → 空字串（可寫）
fn 掛載後綴(可寫: bool) -> &'static str {
    if 可寫 { "" } else { ":ro" }
}

/// 把圖片位元組轉成 data URL（OpenAI 的 image_url 直接用這個格式）。
/// 格式靠檔頭判斷，不看副檔名；不是支援的格式回 None。
/// GUI 的貼圖／拖放與 CLI 的「圖」指令共用這一份。
pub fn 圖片資料網址(位元: &[u8]) -> Option<String> {
    let 格式 = if 位元.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else if 位元.starts_with(&[0xFF, 0xD8]) {
        "jpeg"
    } else if 位元.starts_with(b"GIF8") {
        "gif"
    } else if 位元.len() > 12 && &位元[0..4] == b"RIFF" && &位元[8..12] == b"WEBP" {
        "webp"
    } else {
        return None;
    };
    Some(format!(
        "data:image/{};base64,{}",
        格式,
        general_purpose::STANDARD.encode(位元)
    ))
}

/// 決定這次要用哪個沙箱映像。
///
/// 1. `container.image` 有設 → 一律用它。這是留給「自建合一映像」的路：
///    例如自己烤一個 rust + python + gcc 都在的 image，就不必再靠指令猜。
/// 2. 沒設 → 依指令猜：出現 cargo／rustc 用 rust 映像，其餘用 python。
///
/// 猜測天生不可靠（`cargo` 字串也可能出現在別的地方），所以只要任務會混用
/// 兩種語言，就該走第 1 條。
fn 選映像(指令: &str) -> String {
    let 通用 = 設定值("container", "image", "CONTAINER_IMAGE", "");
    if !通用.trim().is_empty() {
        return 通用.trim().to_string();
    }
    let 用rust = 指令.contains("cargo") || 指令.contains("rustc");
    if 用rust {
        設定值(
            "container",
            "image_rust",
            "CONTAINER_IMAGE_RUST",
            "docker.io/library/rust:1-slim-bookworm",
        )
    } else {
        設定值(
            "container",
            "image_python",
            "CONTAINER_IMAGE_PYTHON",
            "docker.io/library/python:3.12-slim",
        )
    }
}

/// 找 podman 執行檔：優先使用 exe 旁邊的可攜版（podman\ 或同層），其次 PATH。
/// 整合版 release 會把 podman.exe / gvproxy.exe / win-sshproxy.exe 放在 exe 旁，
/// 使用者就不必另外安裝。
fn 找podman() -> Option<&'static str> {
    static 快取: OnceLock<Option<String>> = OnceLock::new();
    快取
        .get_or_init(|| {
            if let Ok(執行檔) = std::env::current_exe() {
                if let Some(目錄) = 執行檔.parent() {
                    for 候選 in [目錄.join("podman").join("podman.exe"), 目錄.join("podman.exe")] {
                        if 候選.is_file() {
                            return Some(候選.to_string_lossy().to_string());
                        }
                    }
                }
            }
            let 可用 = std::process::Command::new("podman")
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            可用.then(|| "podman".to_string())
        })
        .as_deref()
}

/// podman machine 閒置後會自己停掉，導致每個工具呼叫都失敗。
/// 第一次使用時檢查一次，沒跑就啟動（已啟動時幾乎不花時間）。
async fn 確保podman執行中(程式: &str) {
    static 已檢查: OnceLock<()> = OnceLock::new();
    if 已檢查.get().is_some() {
        return;
    }
    // 先看有沒有 machine；完全沒有就得先 init（會下載 VM 映像，第一次比較久）
    let 清單 = tokio::process::Command::new(程式)
        .args(["machine", "list", "--format", "{{.Name}}"])
        .output()
        .await;
    let 有machine = 清單
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);

    if !有machine {
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = "首次使用：建立 podman machine（需下載 VM，請稍候數分鐘）".to_string();
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(900),
            tokio::process::Command::new(程式).args(["machine", "init"]).output(),
        )
        .await;
    }

    let 輸出 = tokio::process::Command::new(程式)
        .args(["machine", "list", "--format", "{{.Running}}"])
        .output()
        .await;
    let 執行中 = 輸出
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("true"))
        .unwrap_or(false);
    if !執行中 {
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = "啟動 podman machine 中…".to_string();
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(300),
            tokio::process::Command::new(程式).args(["machine", "start"]).output(),
        )
        .await;
    }
    let _ = 已檢查.set(());
}

/// 依 podman 的錯誤文字給出可執行的提示。這幾種錯誤很常見，但原始訊息對使用者沒幫助。
fn 容器錯誤提示(_用wsl: bool, 用podman: bool, 錯誤: &str) -> &'static str {
    if !用podman {
        return "";
    }
    // 這個要排在「Cannot connect」前面：兩種症狀的 stderr 會同時出現，
    // 但這一種重開 machine 才會好，不是單純沒啟動。
    if 錯誤.contains("ssh: rejected: connect failed") || 錯誤.contains("open failed") {
        return "\n\n[提示] podman machine 顯示「執行中」，但 VM 內的 podman 服務沒起來\n\
                （多半是 systemd 使用者 session 掛掉）。依序試：\n\
                1) podman machine stop　然後　podman machine start\n\
                2) 還不行：wsl --shutdown，再 podman machine start\n\
                若只是想馬上幹活，可先切到「WSL + Podman」模式。";
    }
    if 錯誤.contains("Cannot connect to Podman") || 錯誤.contains("unable to connect to Podman socket") {
        return "\n\n[提示] Windows 的 podman machine 沒有啟動。\n\
                請開一個終端機執行：podman machine start\n\
                （若你的 podman 只裝在 WSL 裡，請改用「WSL + Podman」模式）";
    }
    if 錯誤.contains("proxyconnect") || 錯誤.contains("pinging container registry") {
        return "\n\n[提示] 映像拉取失敗。podman machine 是獨立 VM，127.0.0.1 的代理在 VM 內連不到；\n\
                若本機已有該映像可忽略此訊息，否則請在 Podman Desktop 關閉代理，或改用 WSL 模式。";
    }
    ""
}


// ==================================================================
// 執行環境：四種模式的差異全部收在這一個 trait 裡
// ==================================================================
// 以前 `容器執事` 裡有一個 match (用wsl, 用podman)，`建立工具清單`、
// `診斷`、錯誤提示又各自再 match 一次。加第五種環境就得改四個地方。
// 現在每種環境自己回答「我叫什麼、有沒有容器、腳本怎麼跑」，
// 呼叫端只認 trait。

/// 一次執行的命令規格。
pub struct 命令規格 {
    pub 程式: String,
    pub 參數: Vec<String>,
    /// 需要補進子行程的環境變數（可攜 bash 的 PATH 就靠這個）
    pub 額外環境: Vec<(String, String)>,
    pub 模式名: &'static str,
}

pub trait 執行環境 {
    /// 給人看的名稱，會出現在工具描述與診斷報告
    fn 名稱(&self) -> &'static str;
    /// 是否有容器隔離
    fn 有容器(&self) -> bool;
    /// 這個環境現在能不能用；不能用就回一句看得懂的說明
    fn 可用(&self) -> Result<(), String> {
        Ok(())
    }
    /// 有 podman 可用的環境回傳執行檔，容器執事 會先確保 machine 在跑
    fn podman程式(&self) -> Option<&'static str> {
        None
    }
    /// 把「容器內視角的腳本」轉成這個環境真正要跑的內容，並決定工作目錄
    fn 準備腳本(&self, 證據路徑: &str, 腳本: &str) -> (String, Option<String>);
    /// 組出可 spawn 的命令
    fn 組命令(&self, 證據路徑: &str, 映像: &str, 可寫: bool, 含限制: bool) -> 命令規格;
}

fn 資源限制(含限制: bool) -> Vec<String> {
    if 含限制 {
        vec!["--memory=512m".into(), "--cpus=1.0".into()]
    } else {
        Vec::new()
    }
}

/// ① WSL + Podman（預設，隔離最完整）
struct Wsl容器;

impl 執行環境 for Wsl容器 {
    fn 名稱(&self) -> &'static str { "WSL + Podman 容器" }
    fn 有容器(&self) -> bool { true }
    fn 準備腳本(&self, _證據路徑: &str, 腳本: &str) -> (String, Option<String>) {
        // /app 已經掛載好，腳本原樣送進去
        (腳本.to_string(), None)
    }
    fn 組命令(&self, 證據路徑: &str, 映像: &str, 可寫: bool, 含限制: bool) -> 命令規格 {
        let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
        let 掛載 = format!("{}:/app{}", 轉為wsl路徑(證據路徑), 掛載後綴(可寫));
        let mut 參數: Vec<String> = vec![
            "-d".into(), distro, "--".into(),
            "podman".into(), "run".into(), "--rm".into(), "-i".into(),
        ];
        參數.extend(資源限制(含限制));
        參數.extend(vec![
            "-v".into(), 掛載, "-w".into(), "/app".into(),
            映像.into(), "bash".into(), "-s".into(),
        ]);
        命令規格 {
            程式: "wsl.exe".into(), 參數, 額外環境: Vec::new(),
            模式名: "WSL + Podman 沙箱",
        }
    }
}

/// ② Windows + Podman（用 exe 旁的可攜版或 PATH 上的 podman）
struct Win容器;

impl 執行環境 for Win容器 {
    fn 名稱(&self) -> &'static str { "Windows + Podman 容器" }
    fn 有容器(&self) -> bool { true }
    fn podman程式(&self) -> Option<&'static str> { 找podman() }
    fn 準備腳本(&self, _證據路徑: &str, 腳本: &str) -> (String, Option<String>) {
        (腳本.to_string(), None)
    }
    fn 組命令(&self, 證據路徑: &str, 映像: &str, 可寫: bool, 含限制: bool) -> 命令規格 {
        // Podman 以 ':' 切分掛載來源與目標，磁碟符的冒號必須靠正斜線路徑才不會被誤判
        let 來源 = 轉為windows路徑(證據路徑);
        let 掛載 = format!("{}:/app{}", 來源, 掛載後綴(可寫));
        let mut 參數: Vec<String> = vec!["run".into(), "--rm".into(), "-i".into()];
        參數.extend(資源限制(含限制));
        參數.extend(vec![
            "-v".into(), 掛載, "-w".into(), "/app".into(),
            映像.into(), "bash".into(), "-s".into(),
        ]);
        命令規格 {
            程式: 找podman().unwrap_or("podman").to_string(),
            參數, 額外環境: Vec::new(),
            模式名: "Windows + Podman 沙箱",
        }
    }
}

/// ③ WSL 無容器：在 WSL 內直接跑，沒有隔離
struct Wsl裸機;

impl 執行環境 for Wsl裸機 {
    fn 名稱(&self) -> &'static str { "WSL 本機（無沙箱）" }
    fn 有容器(&self) -> bool { false }
    fn 準備腳本(&self, 證據路徑: &str, 腳本: &str) -> (String, Option<String>) {
        // wsl.exe 的 current_dir 不會作用到 WSL 內部，只能自己 cd
        let 根 = 轉為wsl路徑(證據路徑);
        (format!("cd '{}' && {}", 根, 取代掛載點(腳本, &根)), None)
    }
    fn 組命令(&self, _證據路徑: &str, _映像: &str, _可寫: bool, _含限制: bool) -> 命令規格 {
        let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
        命令規格 {
            程式: "wsl.exe".into(),
            參數: vec!["-d".into(), distro, "--".into(), "bash".into(), "-s".into()],
            額外環境: Vec::new(),
            模式名: "WSL 本機（無沙箱）",
        }
    }
}

/// ④ Windows 無容器：靠 Git Bash（優先 exe 旁的可攜版）
struct WinBash;

impl 執行環境 for WinBash {
    fn 名稱(&self) -> &'static str { "Windows 本機（Git Bash，無沙箱）" }
    fn 有容器(&self) -> bool { false }
    fn 可用(&self) -> Result<(), String> {
        if 找bash().is_some() {
            return Ok(());
        }
        Err("[錯誤] Windows 無 Podman 模式需要 bash（工具指令為 bash 語法，cmd 無法執行）。\n\
             發行包若附了 gitbash\\ 就在 exe 同層，確認它沒被搬走；\
             或安裝 Git for Windows、設環境變數 GIT_BASH 指向 bash.exe；\
             也可以切換為 WSL 模式。"
            .to_string())
    }
    fn 準備腳本(&self, 證據路徑: &str, 腳本: &str) -> (String, Option<String>) {
        let 根 = 轉為gitbash路徑(證據路徑);
        (取代掛載點(腳本, &根), Some(轉為windows路徑(證據路徑)))
    }
    fn 組命令(&self, _證據路徑: &str, _映像: &str, _可寫: bool, _含限制: bool) -> 命令規格 {
        // 可攜版 bash 用 `bash -s` 非互動啟動時不讀 /etc/profile，PATH 完全靠繼承；
        // 不補它自己的 usr\bin，ls／cat／grep 會全部找不到。
        let mut 路徑們: Vec<String> = Vec::new();
        if let Some(目錄) = bash所在目錄() {
            路徑們.push(目錄);
        }
        // exe 旁的 tools\（目前放 arduino-cli），讓模型直接打 `arduino-cli` 就好
        if let Some(目錄) = 工具目錄() {
            路徑們.push(目錄.to_string_lossy().to_string());
        }
        let mut 額外環境 = Vec::new();
        if !路徑們.is_empty() {
            let 既有 = std::env::var("PATH").unwrap_or_default();
            路徑們.push(既有);
            額外環境.push(("PATH".to_string(), 路徑們.join(";")));
        }
        命令規格 {
            程式: 找bash().unwrap_or("bash").to_string(),
            參數: vec!["-s".into()],
            額外環境,
            模式名: "Windows 本機（Git Bash，無沙箱）",
        }
    }
}

/// 依目前設定挑一個環境實作
pub fn 當前環境() -> Box<dyn 執行環境> {
    match 環境狀態() {
        (true, true) => Box::new(Wsl容器),
        (false, true) => Box::new(Win容器),
        (true, false) => Box::new(Wsl裸機),
        (false, false) => Box::new(WinBash),
    }
}

// ==================================================================
// 開機環境自動探測與一鍵安全降級
// ==================================================================

/// 檢查 WSL 與指定發行版是否可用
fn wsl可用() -> bool {
    let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
    let mut cmd = std::process::Command::new("wsl.exe");
    cmd.args(["-d", &distro, "--", "true"]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

/// 檢查 WSL 內部是否安裝了 podman
fn wsl內podman可用() -> bool {
    let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
    let mut cmd = std::process::Command::new("wsl.exe");
    cmd.args(["-d", &distro, "--", "command", "-v", "podman"]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

/// 開機自動探測：若當前設定的執行環境無法使用，依隔離強度由高到低自動降級。
/// 回傳 `Some(說明文字)` 代表發生了自動降級（供 CLI/GUI 顯示提示）；`None` 代表原環境正常可用。
pub fn 自動探測並降級環境() -> Option<String> {
    let (原wsl, 原podman) = 環境狀態();
    // 1. 先檢查目前設定的環境是否已經可用，可用就直接放行
    let 目前可用 = match (原wsl, 原podman) {
        (true, true) => wsl可用() && wsl內podman可用(),
        (false, true) => 找podman().is_some(),
        (true, false) => wsl可用(),
        (false, false) => 找bash().is_some(),
    };
    if 目前可用 {
        return None;
    }
    // 2. 目前設定不可用，依序尋找最佳替代方案
    let (新wsl, 新podman, 原因) = if wsl可用() && wsl內podman可用() {
        (true, true, "偵測到 WSL + Podman 可用，已自動切換為完整容器沙箱")
    } else if 找podman().is_some() {
        (false, true, "WSL 不可用，已自動降級為 Windows + Podman 容器沙箱")
    } else if wsl可用() {
        (true, false, "未偵測到 Podman，已自動降級為 WSL 本機模式")
    } else if 找bash().is_some() {
        (false, false, "未偵測到 WSL 與 Podman，已自動降級為 Windows Git Bash 模式")
    } else {
        // 連 Git Bash 都沒有時，仍切到 (false, false) 讓 read_file/write_file 原生檔案 API 保持可用
        (false, false, "警告：未偵測到任何虛擬化或 Bash 環境，僅保留原生檔案讀寫功能")
    };
    // 3. 更新記憶體狀態並寫回 config.json，確保後續工具呼叫與 GUI 下拉選單同步
    設環境(新wsl, 新podman);

    Some(format!(
        "[環境自適應] {}（原設定：{}+{} → 現用：{}+{}）",
        原因,
        if 原wsl { "WSL" } else { "Win" },
        if 原podman { "Podman" } else { "無沙箱" },
        if 新wsl { "WSL" } else { "Win" },
        if 新podman { "Podman" } else { "無沙箱" },
    ))
}

async fn 容器執事(證據路徑: &str, 映像: &str, 容器內指令: &str, 可寫: bool) -> String {
    let 環境 = 當前環境();
    let (用wsl, 用podman) = 環境狀態();
    // 先確認工作目錄真的存在。否則 podman／wsl 只會丟一句模糊的
    // "No such file or directory"，看不出是路徑設錯還是環境壞掉。
    if let Some(錯誤) = 工作目錄錯誤(證據路徑) {
        容器失敗次數.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = "啟動失敗（工作目錄不存在）".to_string();
        }
        return 錯誤;
    }
    if let Err(訊息) = 環境.可用() {
        容器失敗次數.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = "啟動失敗（環境不可用）".to_string();
        }
        return 訊息;
    }
    // Windows + Podman：優先用 exe 旁的可攜版，並確認 machine 在執行中
    if let Some(程式) = 環境.podman程式() {
        確保podman執行中(程式).await;
    }
    // 腳本一律走 stdin（bash -s），不再當命令列參數傳：
    // Windows 命令列上限 32767 字元，寫大檔案時內容塞進去會被截斷，
    // 症狀就是 bash 收到殘缺腳本、報 "unexpected EOF while looking for matching '".
    let (腳本, 起始目錄) = 環境.準備腳本(證據路徑, 容器內指令);

    let 熔斷秒數: u64 = 設定值("container", "timeout_secs", "CONTAINER_TIMEOUT_SECS", "30")
        .parse().unwrap_or(30);
    容器執行次數.fetch_add(1, Ordering::Relaxed);
    // 已經確定這個環境不支援 cgroup 時，就別再帶限制去撞一次失敗的啟動
    let mut 退讓 = !CGROUP可用.load(Ordering::Relaxed);
    loop {
        let 規格 = 環境.組命令(證據路徑, 映像, 可寫, !退讓);
        let 模式名 = 規格.模式名;
        if let Ok(mut 最近) = 最近容器狀態.lock() {
            *最近 = if 退讓 {
                format!("執行中（{}，已停用資源限制）", 模式名)
            } else {
                format!("執行中（{}）", 模式名)
            };
        }
        let mut 命令 = tokio::process::Command::new(&規格.程式);
        命令
            .args(&規格.參數)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (鍵, 值) in &規格.額外環境 {
            命令.env(鍵, 值);
        }
        if let Some(目錄) = 起始目錄.as_ref() {
            命令.current_dir(目錄);
        }
        let 腳本參照 = &腳本;
        let 執行 = async move {
            use tokio::io::AsyncWriteExt;
            let mut 子 = 命令.spawn()?;
            if let Some(mut 進) = 子.stdin.take() {
                let _ = 進.write_all(腳本參照.as_bytes()).await;
                let _ = 進.shutdown().await;
            }
            子.wait_with_output().await
        };
        match tokio::time::timeout(std::time::Duration::from_secs(熔斷秒數), 執行).await {
            Ok(Ok(輸出)) => {
                let 標準輸出 = String::from_utf8_lossy(&輸出.stdout);
                let 標準錯誤 = String::from_utf8_lossy(&輸出.stderr);
                let 狀態碼 = 輸出.status.code().unwrap_or(-1);
                // cgroup 不可用時 --memory/--cpus 會讓 podman 啟動即失敗；
                // 移除限制再試一次，總比整個沙箱不能用好。
                if 狀態碼 != 0 && !退讓 && 標準錯誤.contains("cgroup") {
                    退讓 = true;
                    // 記下來：同一台機器後續的容器呼叫直接跳過限制，省掉一次白跑
                    CGROUP可用.store(false, Ordering::Relaxed);
                    continue;
                }
                if 狀態碼 == 0 {
                    容器成功次數.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut 最近) = 最近容器狀態.lock() {
                        *最近 = format!("已結束（{}，執行成功）", 模式名);
                    }
                    let 備註 = if 退讓 {
                        "\n[注意] 此環境不支援 cgroup 資源限制，本次未套用 --memory／--cpus"
                    } else {
                        ""
                    };
                    break format!("執行成功 (狀態碼 0):\n{}{}", 標準輸出, 備註);
                } else {
                    容器失敗次數.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut 最近) = 最近容器狀態.lock() {
                        *最近 = format!("已結束（{}，執行失敗）", 模式名);
                    }
                    break format!(
                        "執行失敗 (狀態碼 {}):\n標準輸出:\n{}\n標準錯誤:\n{}{}",
                        狀態碼,
                        標準輸出,
                        標準錯誤,
                        容器錯誤提示(用wsl, 用podman, &標準錯誤)
                    );
                }
            }
            Ok(Err(e)) => {
                容器失敗次數.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut 最近) = 最近容器狀態.lock() {
                    *最近 = "啟動失敗".to_string();
                }
                break format!("無法啟動 {} : {}", 模式名, e);
            }
            Err(_) => {
                容器熔斷次數.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut 最近) = 最近容器狀態.lock() {
                    *最近 = format!("已熔斷（{}，超過 {} 秒）", 模式名, 熔斷秒數);
                }
                break format!(
                    "[熔斷] {} 執行超過 {} 秒已強制終止（無窮迴圈防護）",
                    模式名, 熔斷秒數
                );
            }
        }
    }
}

pub async fn 執行網頁搜索(用戶: &Client, 查詢: &str, 最大筆數: u32) -> 結局<String> {
    let 首選 = 設定值("", "search_provider", "WEB_SEARCH_PROVIDER", "auto")
        .trim().to_ascii_lowercase();

    let mut 錯誤: Vec<String> = Vec::new();

    if 首選 == "auto" || 首選 == "ollama" {
        match 搜索_ollama(用戶, 查詢, 最大筆數).await {
            Ok(文) => return Ok(文),
            Err(e) => 錯誤.push(format!("Ollama：{}", e)),
        }
    }
    if 首選 == "auto" || 首選 == "deepseek" {
        match 搜索_deepseek(用戶, 查詢, 最大筆數).await {
            Ok(文) => return Ok(文),
            Err(e) => 錯誤.push(format!("DeepSeek：{}", e)),
        }
    }

    Err(format!("所有搜尋來源皆失敗 → {}", 錯誤.join("；")).into())
}

async fn 搜索_ollama(用戶: &Client, 查詢: &str, 最大筆數: u32) -> 結局<String> {
    let 金鑰 = 設定值("ollama", "api_key", "OLLAMA_API_KEY", "");
    if 金鑰.trim().is_empty() {
        return Err("未設定 api_key".into());
    }
    let 端點 = 修剪尾斜線(&設定值("ollama", "search_url", "OLLAMA_SEARCH_URL", "https://ollama.com/api"));
    let 回應 = 用戶
        .post(format!("{}/web_search", 端點))
        .bearer_auth(金鑰)
        .json(&json!({"query": 查詢, "max_results": 最大筆數.max(1).min(10)}))
        .send().await?;
    if !回應.status().is_success() {
        let 狀態 = 回應.status();
        let 內文 = 回應.text().await.unwrap_or_default();
        return Err(format!("HTTP {} {}", 狀態, 內文.chars().take(120).collect::<String>()).into());
    }
    let 值: Value = 回應.json().await?;
    let 結果陣列 = 值.get("results").and_then(Value::as_array).ok_or("回傳缺少 results")?;
    Ok(格式化搜索結果(結果陣列))
}

async fn 搜索_deepseek(用戶: &Client, 查詢: &str, 最大筆數: u32) -> 結局<String> {
    let 金鑰 = 設定值("deepseek", "api_key", "DEEPSEEK_API_KEY", "");
    if 金鑰.trim().is_empty() {
        return Err("未設定 api_key".into());
    }
    let 端點 = 修剪尾斜線(&設定值("deepseek", "search_url", "DEEPSEEK_SEARCH_URL", "https://api.deepseek.com/v1/tools"));
    let 回應 = 用戶
        .post(format!("{}/search", 端點))
        .bearer_auth(金鑰)
        .json(&json!({"query": 查詢, "count": 最大筆數.max(1).min(10), "need_content": true}))
        .send().await?;
    if !回應.status().is_success() {
        let 狀態 = 回應.status();
        let 內文 = 回應.text().await.unwrap_or_default();
        return Err(format!("HTTP {} {}", 狀態, 內文.chars().take(120).collect::<String>()).into());
    }
    let 值: Value = 回應.json().await?;
    let 結果陣列 = 值.get("results").and_then(Value::as_array).ok_or("回傳缺少 results")?;
    Ok(格式化搜索結果(結果陣列))
}

fn 格式化搜索結果(結果陣列: &[Value]) -> String {
    let 摘要: Vec<String> = 結果陣列.iter().map(|r| {
        let 標題 = r.get("title").and_then(Value::as_str).unwrap_or("");
        let 網址 = r.get("url").and_then(Value::as_str).unwrap_or("");
        let 內容 = r.get("content").and_then(Value::as_str)
            .or_else(|| r.get("snippet").and_then(Value::as_str)).unwrap_or("");
        let 內容: String = 內容.chars().take(1500).collect();
        format!("【{}】{}
{}
", 標題, 網址, 內容)
    }).collect();
    if 摘要.is_empty() { "（搜尋無結果）".to_string() } else { 摘要.join("
") }
}

/// 串流回應的累加器。
///
/// 有些伺服器（尤其是只實作 SSE 的本地推理引擎）不支援非串流請求，
/// 但下游（Message 解析、工具呼叫）只認得「一整包」的回應。
/// 所以這裡把 delta 一片片黏回一般回應的形狀，讓上層完全不必知道自己是不是串流來的。
#[derive(Default)]
struct 串流累加 {
    內容: String,
    推理: String,
    工具: Vec<Value>,
    結束原因: String,
    用量: Option<Value>,
}

impl 串流累加 {
    /// 吃一行 `data: {...}` 的內容；回傳 true 代表收到 [DONE]
    fn 吃(&mut self, 資料: &str) -> bool {
        if 資料.trim() == "[DONE]" {
            return true;
        }
        let Ok(值) = serde_json::from_str::<Value>(資料) else {
            return false;
        };
        if let Some(用量) = 值.get("usage").filter(|u| !u.is_null()) {
            self.用量 = Some(用量.clone());
        }
        let Some(選擇) = 值.pointer("/choices/0") else {
            return false;
        };
        if let Some(因) = 選擇.get("finish_reason").and_then(Value::as_str) {
            if !因.is_empty() {
                self.結束原因 = 因.to_string();
            }
        }
        let Some(差) = 選擇.get("delta") else {
            return false;
        };
        if let Some(文) = 差.get("content").and_then(Value::as_str) {
            self.內容.push_str(文);
        }
        // DeepSeek 這類會把思考過程分開送，留著讓上層自己決定要不要顯示
        if let Some(文) = 差.get("reasoning_content").and_then(Value::as_str) {
            self.推理.push_str(文);
        }
        if let Some(呼叫組) = 差.get("tool_calls").and_then(Value::as_array) {
            for 呼叫 in 呼叫組 {
                let 序 = 呼叫.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                while self.工具.len() <= 序 {
                    self.工具.push(json!({
                        "id": "", "type": "function",
                        "function": { "name": "", "arguments": "" }
                    }));
                }
                let 目標 = &mut self.工具[序];
                if let Some(id) = 呼叫.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        目標["id"] = json!(id);
                    }
                }
                // name 通常只送一次完整值，但少數實作會切片送；相同就別重複疊
                if let Some(名) = 呼叫.pointer("/function/name").and_then(Value::as_str) {
                    let 舊 = 目標["function"]["name"].as_str().unwrap_or("").to_string();
                    if 舊.is_empty() {
                        目標["function"]["name"] = json!(名);
                    } else if 名 != 舊 {
                        目標["function"]["name"] = json!(format!("{}{}", 舊, 名));
                    }
                }
                // arguments 一定是切片累加，這是工具呼叫在串流下最容易出錯的地方
                if let Some(參) = 呼叫.pointer("/function/arguments").and_then(Value::as_str) {
                    let 舊 = 目標["function"]["arguments"].as_str().unwrap_or("");
                    目標["function"]["arguments"] = json!(format!("{}{}", 舊, 參));
                }
            }
        }
        false
    }

    fn 組裝(&self) -> Value {
        let mut 訊息 = json!({ "role": "assistant", "content": self.內容 });
        if !self.推理.is_empty() {
            訊息["reasoning_content"] = json!(self.推理);
        }
        if !self.工具.is_empty() {
            訊息["tool_calls"] = json!(self.工具);
        }
        let mut 回 = json!({
            "choices": [{ "message": 訊息, "finish_reason": self.結束原因 }]
        });
        if let Some(用量) = &self.用量 {
            回["usage"] = 用量.clone();
        }
        回
    }
}

/// 把請求體改成串流模式
fn 開啟串流(體: Vec<u8>) -> 結局<Vec<u8>> {
    let mut 根: Value = serde_json::from_slice(&體)?;
    根["stream"] = json!(true);
    Ok(serde_json::to_vec(&根)?)
}

/// 讀完整個 SSE 串流，黏回一般回應的 JSON。
async fn 收集串流(mut 回應: reqwest::Response) -> 結局<Vec<u8>> {
    let mut 累加 = 串流累加::default();
    let mut 緩衝: Vec<u8> = Vec::new();
    while let Some(塊) = 回應.chunk().await? {
        緩衝.extend_from_slice(&塊);
        while let Some(換行) = 緩衝.iter().position(|b| *b == b'\n') {
            let 行: Vec<u8> = 緩衝.drain(..=換行).collect();
            let 行 = String::from_utf8_lossy(&行);
            let 行 = 行.trim();
            if 行.is_empty() || 行.starts_with(':') {
                continue;
            }
            let Some(資料) = 行.strip_prefix("data:") else {
                continue;
            };
            if 累加.吃(資料.trim()) {
                return Ok(serde_json::to_vec(&累加.組裝())?);
            }
        }
    }
    // 沒收到 [DONE] 就斷線：已收到的內容照樣交出去，總比整段丟掉好
    Ok(serde_json::to_vec(&累加.組裝())?)
}

/// 所有後端共用的 HTTP 傳輸層；適配器只負責給出端點、標頭與格式翻譯。
pub async fn 寄柬(
    用戶: &Client,
    適配器: &dyn 後端適配器,
    請求: &對話請求<'_>,
) -> 結局<Vec<u8>> {
    let 逾時秒數: u64 = 設定值("", "timeout_secs", "AI_TIMEOUT_SECS", "300")
        .parse()
        .unwrap_or(300);

    // 工具開關在傳輸層統一守門：即使呼叫端傳了 tools，off/auto(false) 也不會送出去
    let 體 = 適配器.編碼請求(請求)?;
    let 體 = if 適配器.送出工具() {
        體
    } else {
        濾為純文字請求(體)?
    };

    // 有些本地推理引擎只實作 SSE，非串流會直接掛住。開啟後把 delta 黏回一整包，
    // 上層看到的形狀完全一樣。
    let 用串流 = 設定布林("", "stream", "AI_STREAM", false);
    let 體 = if 用串流 { 開啟串流(體)? } else { 體 };

    let mut 柬 = 用戶
        .post(適配器.端點())
        .timeout(Duration::from_secs(逾時秒數))
        .body(體);

    for (名, 值) in 適配器.標頭()? {
        柬 = 柬.header(名, 值);
    }

    let 善 = 柬.send().await?;
    let 狀態 = 善.status();
    if !狀態.is_success() {
        let 原始 = Vec::from(善.bytes().await?);
        return Err(format!(
            "[{}] HTTP {}：{}",
            適配器.名稱(),
            狀態,
            String::from_utf8_lossy(&原始)
        )
        .into());
    }

    // 直接讀取原始位元組流，不做任何 JSON 字串轉換
    let 原始 = if 用串流 {
        收集串流(善).await?
    } else {
        Vec::from(善.bytes().await?)
    };

    適配器.正規化響應(原始)
}
static 本機引擎行程: Mutex<Option<tokio::process::Child>> = Mutex::new(None);

/// 判斷端點是否指向本機 8080 埠（只有選用自研本機引擎時才觸發喚醒，不浪費任何待機功耗）
fn 是本機自研端點(端點: &str) -> bool {
    (端點.contains("127.0.0.1") || 端點.contains("localhost")) && 端點.contains(":8080")
}

/// 透過 TCP 探測本機 8080 埠是否已開啟
async fn 本機引擎已就緒() -> bool {
    tokio::time::timeout(
        Duration::from_millis(200),
        tokio::net::TcpStream::connect("127.0.0.1:8080"),
    )
    .await
    .map(|r| r.is_ok())
    .unwrap_or(false)
}

/// 若目前適配器指向本機 8080 埠且尚未啟動，則在 WSL2 背景無黑框喚醒 `ling_server`
pub async fn 確保本機引擎執行中(適配器: &dyn 後端適配器) -> Result<(), String> {
    if !是本機自研端點(適配器.端點()) {
        return Ok(());
    }
    if 本機引擎已就緒().await {
        return Ok(());
    }

    let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
    let 執行檔路徑 = 設定值(
        "",
        "local_engine_bin",
        "LOCAL_ENGINE_BIN",
        "~/ling_server/target/release/ling_server",
    );

    let mut 命令 = tokio::process::Command::new("wsl.exe");
    命令.args(["-d", &distro, "--", "bash", "-c", &執行檔路徑])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    // Windows 專屬：CREATE_NO_WINDOW (0x08000000)，確保背景啟動時完全不彈出黑框終端機
    #[cfg(target_os = "windows")]
    {
        命令.creation_flags(0x08000000);
    }

    let 子行程 = 命令
        .spawn()
        .map_err(|e| format!("無法在 WSL2 啟動本機推論引擎：{}", e))?;

    if let Ok(mut 鎖) = 本機引擎行程.lock() {
        *鎖 = Some(子行程);
    }

    // 輪詢等待埠號就緒（最多等 15 秒，預留未來載入 4.5GB 模型權重的時間）
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if 本機引擎已就緒().await {
            return Ok(());
        }
    }

    Err("WSL2 本機推論引擎啟動逾時（15 秒內未監聽 8080 埠）".to_string())
}

/// 關閉「馭笈」時呼叫：終止背景推論引擎並釋放 RTX 3050 顯存
pub fn 關閉本機引擎() {
    let 曾經啟動 = 本機引擎行程
        .lock()
        .ok()
        .and_then(|mut 鎖| 鎖.take())
        .map(|mut 子行程| {
            let _ = 子行程.start_kill();
        })
        .is_some();

    // 同步通知 WSL2 內部結束殘留的 ling_server 進程，確保 6GB VRAM 徹底歸零
    if 曾經啟動 {
        let distro = 設定值("container", "wsl_distro", "PODMAN_WSL_DISTRO", "Ubuntu-22.04");
        let mut 清理 = std::process::Command::new("wsl.exe");
        清理.args(["-d", &distro, "--", "pkill", "-f", "ling_server"]);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            清理.creation_flags(0x08000000);
        }
        let _ = 清理.output();
    }
}

#[cfg(test)]
mod 測試 {
    use super::*;
    use crate::Message;
    use std::borrow::Cow;

    #[test]
    fn 工作目錄可展開環境變數與波浪號() {
        // 發行包預設值靠這個才能跨機器使用
        let 家 = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_default();
        if !家.is_empty() {
            let 家斜線 = 家.replace('\\', "/");
            assert_eq!(展開路徑("%USERPROFILE%/work"), format!("{}/work", 家斜線));
            assert_eq!(展開路徑("~/work"), format!("{}/work", 家斜線));
        }
        // 反斜線一律轉正斜線，路徑比對才不會因為分隔符不同而失準
        assert_eq!(展開路徑("C:\\temp\\工作"), "C:/temp/工作");
        // 認不得的變數保持原樣，不要吞掉使用者的輸入
        assert_eq!(展開路徑("%不存在的變數%/x"), "%不存在的變數%/x");
    }

    // ---- 工具能力 ----

    #[test]
    fn 解析ollama真實能力標記() {
        // 實測：兩個模型都沒有 tools
        assert!(!解析能力(&json!({ "capabilities": ["completion", "vision"] })));
        assert!(!解析能力(&json!({ "capabilities": ["thinking", "completion"] })));
        assert!(解析能力(&json!({ "capabilities": ["completion", "tools"] })));
        assert!(!解析能力(&json!({ "model_info": {} })));
    }

    #[test]
    fn 三種策略與探測結果的組合() {
        let mut 設定 = 工具設定::新建(工具策略::自動, false);
        assert!(!設定.送出()); // 未探測 → 保守 false
        設定.探測結果 = Some(true);
        assert!(設定.送出());
        設定.策略 = 工具策略::關閉;
        assert!(!設定.送出()); // off 覆寫探測結果
        設定.策略 = 工具策略::開啟;
        assert!(設定.送出());

        let 雲端 = 工具設定::新建(工具策略::自動, true);
        assert!(雲端.送出()); // OpenRouter 保守 true
    }

    #[test]
    fn 關閉工具時請求完全不含任何工具痕跡() {
        let 體 = serde_json::to_vec(&json!({
            "model": "qwen2.5vl:7b",
            "messages": [
                { "role": "user", "content": "跑個程式" },
                { "role": "assistant", "content": null, "tool_calls": [{"id":"c0","type":"function","function":{"name":"行沙箱代碼","arguments":"{}"}}] },
                { "role": "tool", "content": "執行成功", "tool_call_id": "c0" },
                { "role": "user", "content": "然後呢" }
            ],
            "tools": [{ "type": "function", "function": { "name": "行沙箱代碼" } }]
        }))
        .unwrap();

        let 結果 = 濾為純文字請求(體).unwrap();
        let v: Value = serde_json::from_slice(&結果).unwrap();
        assert!(v.get("tools").is_none());
        // tool 訊息與「只有 tool_calls、沒有內文」的 assistant 訊息都應被移除
        assert_eq!(v["messages"].as_array().unwrap().len(), 2);
        assert_eq!(v["messages"][0]["content"], "跑個程式");
        assert_eq!(v["messages"][1]["content"], "然後呢");
        // 不得留下 content 為 null 又沒有 tool_calls 的訊息，否則供應商回 400
        for 訊息 in v["messages"].as_array().unwrap() {
            assert!(!內容為空(訊息), "不應留下空內容訊息：{}", 訊息);
        }
    }

    #[test]
    fn 純文字請求若已乾淨則原封不動() {
        let 體 = br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#.to_vec();
        let 指標 = 體.as_ptr();
        let 結果 = 濾為純文字請求(體).unwrap();
        assert_eq!(結果.as_ptr(), 指標);
    }

    // ---- 原有格式正規化 ----

    fn 建通用適配器() -> 通用後端 {
        通用後端 {
            顯示名: "測試供應商".to_string(),
            端點: "https://example.com/v1/chat/completions".to_string(),
            模型: "test-model".to_string(),
            金鑰: "test-key".to_string(),
            工具: 工具設定::新建(工具策略::開啟, true),
        }
    }

    #[test]
    fn 通用後端把多模態內容陣列轉純文字() {
        let a = 建通用適配器();
        let 原始 = serde_json::to_vec(&json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "哈囉" },
                        { "type": "text", "text": "世界" }
                    ]
                }
            }]
        }))
        .unwrap();

        let 結果 = a.正規化響應(原始).unwrap();
        let v: Value = serde_json::from_slice(&結果).unwrap();
        assert_eq!(v["choices"][0]["message"]["content"], "哈囉世界");
    }

    #[test]
    fn 相容格式無差異時傳回原始位元組() {
        let a = 建通用適配器();
        let 原始 = r#"{"choices":[{"message":{"role":"assistant","content":"安安"}}]}"#
            .as_bytes()
            .to_vec();
        let 指標 = 原始.as_ptr();
        let 結果 = a.正規化響應(原始).unwrap();
        assert_eq!(結果.as_ptr(), 指標);
    }

    #[test]
    fn 帶圖訊息序列化成多模態陣列() {
        let 圖片 = vec!["data:image/png;base64,AAA".to_string()];
        let 訊息集 = vec![
            Message::起會("user", "純文字訊息"),
            Message::帶圖("user", "這張圖錯在哪", 圖片),
        ];
        let 請求 = 對話請求 {
            model: Cow::Borrowed("m"),
            messages: &訊息集,
            tools: None,
        };
        let v: Value = serde_json::to_value(&請求).unwrap();
        // 沒有圖的訊息必須還是字串，零拷貝路徑不能被改動
        assert_eq!(v["messages"][0]["content"], "純文字訊息");
        // 有圖的才變成陣列：先文字，後圖片
        assert_eq!(v["messages"][1]["content"][0]["type"], "text");
        assert_eq!(v["messages"][1]["content"][0]["text"], "這張圖錯在哪");
        assert_eq!(v["messages"][1]["content"][1]["type"], "image_url");
        assert_eq!(
            v["messages"][1]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAA"
        );
    }

    #[test]
    fn 設值只改指定鍵不動其他設定() {
        // 這條是防回歸：舊版把「節點物件」當成整份設定寫回，
        // 一改 appearance 就會把 config.json 洗成只剩那個節點，金鑰全沒。
        let mut 設定 = json!({
            "coarena": { "api_key": "sk-不該消失" },
            "container": { "use_wsl": true },
            "evidence_path": "C:/work"
        });
        assert!(設值進(&mut 設定, "appearance", "bg", "#101010"));
        assert!(設值進(&mut 設定, "", "evidence_path", "D:/x"));

        assert_eq!(設定["appearance"]["bg"], "#101010");
        assert_eq!(設定["evidence_path"], "D:/x");
        // 其餘節點必須原封不動
        assert_eq!(設定["coarena"]["api_key"], "sk-不該消失");
        assert_eq!(設定["container"]["use_wsl"], true);
        // 節點不存在時要順手建立，否則 appearance 永遠存不進去
        assert!(設值進(&mut 設定, "新節點", "k", "v"));
        assert_eq!(設定["新節點"]["k"], "v");
        // 但節點若存在卻不是物件，就不該硬改
        設定["壞節點"] = json!(42);
        assert!(!設值進(&mut 設定, "壞節點", "k", "v"));
        assert_eq!(設定["壞節點"], 42);
    }

    #[test]
    fn 串流把文字片段黏成一整包() {
        let mut 累加 = 串流累加::default();
        for 片 in [
            r#"{"choices":[{"delta":{"role":"assistant","content":"你"}}]}"#,
            r#"{"choices":[{"delta":{"content":"好"}}]}"#,
            r#"{"choices":[{"delta":{"content":"，世界"},"finish_reason":"stop"}]}"#,
        ] {
            assert!(!累加.吃(片));
        }
        assert!(累加.吃("[DONE]"));
        let 回 = 累加.組裝();
        assert_eq!(回["choices"][0]["message"]["content"], "你好，世界");
        assert_eq!(回["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn 串流的工具參數是分片黏合的() {
        // 這是串流最容易出錯的地方：arguments 是一片片送來的，黏錯就變成壞 JSON
        let mut 累加 = 串流累加::default();
        for 片 in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"bash","arguments":""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"comm"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]}}]}"#,
        ] {
            累加.吃(片);
        }
        let 回 = 累加.組裝();
        let 呼叫 = &回["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(呼叫["id"], "call_1");
        assert_eq!(呼叫["function"]["name"], "bash");
        assert_eq!(呼叫["function"]["arguments"], r#"{"command":"ls"}"#);
        // 黏出來的必須是合法 JSON
        let 解析: Value = serde_json::from_str(呼叫["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(解析["command"], "ls");
    }

    #[test]
    fn 串流只有工具呼叫沒有文字() {
        let mut 累加 = 串流累加::default();
        累加.吃(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file","arguments":"{}"}}]}}]}"#);
        let 回 = 累加.組裝();
        assert_eq!(回["choices"][0]["message"]["content"], "");
        assert_eq!(回["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "read_file");
    }

    #[test]
    fn 開啟串流只動stream欄位() {
        let 原 = serde_json::to_vec(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]})).unwrap();
        let 後: Value = serde_json::from_slice(&開啟串流(原).unwrap()).unwrap();
        assert_eq!(後["stream"], true);
        assert_eq!(後["model"], "m");
        assert_eq!(後["messages"][0]["content"], "hi");
    }

    #[test]
    fn 三種後端與工具清單() {
        assert_eq!(後端種類::解析("deepseek"), Some(後端種類::DeepSeek));
        assert_eq!(後端種類::解析("ds"), Some(後端種類::DeepSeek));
        assert_eq!(後端種類::解析("coarena"), Some(後端種類::Coarena));
        assert_eq!(後端種類::解析("generic"), Some(後端種類::通用));
        assert!(後端種類::選單().contains("deepseek"));
        assert!(!後端種類::選單().contains("ollama"), "舊後端不該再出現在選單");

        // 舊版的獨立後端名稱一律導到通用，實際供應商另外指定
        for 舊名 in ["openrouter", "ollama", "lmstudio", "lm-studio"] {
            assert_eq!(後端種類::解析(舊名), Some(後端種類::通用), "{} 應導到通用", 舊名);
        }
        assert_eq!(後端種類::舊名轉供應商("ollama"), Some("ollama"));
        assert_eq!(後端種類::舊名轉供應商("lm-studio"), Some("lmstudio"));
        assert_eq!(後端種類::舊名轉供應商("deepseek"), None);

        // 所有後端都有五個工具：bash / read_file / write_file / web_search / fetch_url
        for 種類 in [後端種類::DeepSeek, 後端種類::Coarena, 後端種類::通用] {
            let 工具 = 建立工具清單(種類);
            let 名稱: Vec<&str> = 工具[..5].iter().map(|t| t["function"]["name"].as_str().unwrap_or("")).collect();
            assert_eq!(名稱, vec!["bash", "read_file", "write_file", "web_search", "fetch_url"]);
        }
        // DeepSeek 另有兩個服務端工具並存
        let ds工具 = 建立工具清單(後端種類::DeepSeek);
        assert_eq!(ds工具.len(), 7);
        assert!(ds工具.iter().any(|t| t["type"] == "deepseek_web_search"));
        assert!(ds工具.iter().any(|t| t["type"] == "deepseek_read_url"));
        // 其他後端只有五個工具
        assert_eq!(建立工具清單(後端種類::通用).len(), 5);
    }

    #[test]
    fn 淨化容器路徑去除多餘前綴() {
        let 證據 = "C:/善";
        assert_eq!(淨化容器路徑("善/src/main.rs", 證據), "src/main.rs");
        assert_eq!(淨化容器路徑(r"C:\善\src\main.rs", 證據), "src/main.rs");
        assert_eq!(淨化容器路徑("/app/善/Cargo.toml", 證據), "Cargo.toml");
        assert_eq!(淨化容器路徑("src/main.rs", 證據), "src/main.rs");
    }

    #[test]
    fn 模型給絕對路徑也能化為相對路徑() {
        // 學校那次的實際情況：工作目錄是 sketch 資料夾，模型卻回傳絕對路徑，
        // 舊版會拼成 C:/work/sk/work/sk/Blink.ino 然後說檔案不存在。
        let 證據 = "C:/work/sk";
        assert_eq!(淨化容器路徑("C:/work/sk/Blink.ino", 證據), "Blink.ino");
        assert_eq!(淨化容器路徑(r"C:\work\sk\sub\a.ino", 證據), "sub/a.ino");
        assert_eq!(淨化容器路徑("/mnt/c/work/sk/Blink.ino", 證據), "Blink.ino");
        assert_eq!(淨化容器路徑("/app/Blink.ino", 證據), "Blink.ino");
        // 大小寫不敏感（Windows 路徑本來就如此）
        assert_eq!(淨化容器路徑("c:/WORK/SK/Blink.ino", 證據), "Blink.ino");
    }

    #[test]
    fn 解碼文字認得gbk與各種bom() {
        // Arduino IDE 在中文 Windows 存 .ino 常用 ANSI（GBK）
        let gbk = [0xD6u8, 0xD0, 0xCE, 0xC4];
        let (文, 編碼) = 解碼文字(&gbk);
        assert_eq!(文, "中文");
        assert_eq!(編碼, "GB18030");

        let (文, 編碼) = 解碼文字(b"void setup() {}");
        assert_eq!(文, "void setup() {}");
        assert_eq!(編碼, "UTF-8");

        let 帶bom = [0xEFu8, 0xBB, 0xBF, b'h', b'i'];
        let (文, 編碼) = 解碼文字(&帶bom);
        assert_eq!(文, "hi");
        assert_eq!(編碼, "UTF-8 BOM");

        let utf16: Vec<u8> = [0xFFu8, 0xFE].iter().copied()
            .chain("中".encode_utf16().flat_map(|u| u.to_le_bytes()))
            .collect();
        let (文, 編碼) = 解碼文字(&utf16);
        assert_eq!(文, "中");
        assert_eq!(編碼, "UTF-16LE");
    }

    #[test]
    fn 掛載後綴依工具意圖判斷() {
        assert_eq!(掛載後綴(false), ":ro");  // read_file
        assert_eq!(掛載後綴(true), "");      // write_file / bash
    }

    #[test]
    fn html轉純文字去掉腳本註解與空行() {
        let html = r#"<html><head><title>T</title>
        <!-- 這段註解不該出現在結果裡 -->
        <style>.a { color: red }</style>
        <script>if (a<b) { console.log("x>y") }</script></head>
        <body><div></div><div></div><h1>標題</h1><p>第一段 &amp; 內容</p><p>第二段</p></body></html>"#;
        let 文 = html轉文字(html);
        assert!(!文.contains("console.log"), "腳本內容應被移除");
        assert!(!文.contains("註解"), "HTML 註解應被移除");
        assert!(!文.contains("color: red"), "樣式應被移除");
        assert!(文.contains("標題"));
        assert!(文.contains("第一段 & 內容"), "實體應被解碼");
        assert!(文.contains("第二段"));
        assert!(!文.starts_with('\n'), "開頭不應有空行");
        assert!(!文.contains("\n\n"), "不應出現連續空行");
    }

    #[test]
    fn bash描述反映當前環境與逾時() {
        let 工具 = 建立工具清單(後端種類::Coarena);
        let 描述 = 工具[0]["function"]["description"].as_str().unwrap_or("");
        println!("目前 bash 描述：{}", 描述);
        assert!(描述.contains("/app"));
        assert!(描述.contains("秒"));
        assert!(!描述.contains("隔離的 Linux 沙箱容器"), "舊的過時描述不應殘留");
    }

    #[test]
    fn 三道安全防線測試() {
        assert!(檢查路徑穿越("../../test_escape.txt").is_err());
        assert!(檢查路徑穿越("..\\..\\secret.txt").is_err());
        assert!(檢查路徑穿越("/etc/shadow").is_err());
        assert!(檢查路徑穿越("src/main.rs").is_ok());

        assert!(檢查危險指令("rm -rf /").is_err());
        assert!(檢查危險指令("cat /etc/shadow").is_err());
        assert!(檢查危險指令(":(){ :|:& };:").is_err());
        assert!(檢查危險指令("python3 main.py").is_ok());
    }

    #[test]
    fn windows路徑轉wsl路徑() {
        assert_eq!(轉為wsl路徑("C:/善"), "/mnt/c/善");
        assert_eq!(轉為wsl路徑(r"C:\Users\acer"), "/mnt/c/Users/acer");
        assert_eq!(轉為wsl路徑("/mnt/c/善"), "/mnt/c/善");
    }

    #[test]
    fn wsl路徑轉windows路徑() {
        assert_eq!(轉為windows路徑("/mnt/c/善"), "C:/善");
        assert_eq!(轉為windows路徑("/mnt/d/專案/資料"), "D:/專案/資料");
        assert_eq!(轉為windows路徑("/mnt/c"), "C:/");
        assert_eq!(轉為windows路徑("D:/專案"), "D:/專案");
        assert_eq!(轉為windows路徑(r"C:\善"), "C:/善");
    }

    #[test]
    fn deepseek請求自動注入日期提醒() {
        let 適配器 = DeepSeek {
            端點: "https://api.deepseek.com/v1/chat/completions".to_string(),
            模型: "deepseek-flash".to_string(),
            金鑰: "test".to_string(),
            工具: 工具設定::新建(工具策略::開啟, true),
        };
        let 訊息集 = vec![Message::起會("user", "今天的新聞")];
        let 請求 = 對話請求 {
            model: Cow::Borrowed("deepseek-flash"),
            messages: &訊息集,
            tools: None,
        };
        let 體 = 適配器.編碼請求(&請求).unwrap();
        let v: Value = serde_json::from_slice(&體).unwrap();
        let 首則 = &v["messages"][0];
        assert_eq!(首則["role"], "system");
        let 內容 = 首則["content"].as_str().unwrap();
        assert!(內容.contains("latest_reminder"));
        assert!(內容.contains("星期"));
        // 日期格式 YYYY-MM-DD
        assert!(內容.chars().filter(|c| *c == '-').count() >= 2);
    }
        #[test]
    fn 當前環境與降級邏輯不崩潰() {
        // 驗證無論系統裝了什麼工具，呼叫探測函式皆能安全執行且狀態一致
        let _ = 自動探測並降級環境();
        let (w, p) = 環境狀態();
        let env = 當前環境();
        assert_eq!(env.有容器(), p);
        if w && p {
            assert!(env.名稱().contains("WSL"));
        }
    }

}
