mod adapter;
mod gui;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::error::Error;
use std::io::Write;

use crate::adapter::{建立適配器, 後端種類, 後端適配器, 工具策略};

// 定義專用的 Result 型別，以兼容 tokio 的非同步錯誤
pub(crate) type 結局<T> = Result<T, Box<dyn Error + Send + Sync>>;

// ================= 結構體定義（全面支援零拷貝借用） =================

#[derive(Serialize, Debug)]
pub(crate) struct 對話請求<'q> {
    model: Cow<'q, str>,
    messages: &'q [Message<'q>],
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'q [Value]>,
}

#[derive(Deserialize, Clone, Debug)]
struct Message<'q> {
    #[serde(borrow)]
    role: Cow<'q, str>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    content: Option<Cow<'q, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ToolCall>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    /// 圖片附件，每個元素是 `data:image/png;base64,...`。
    /// 空的時候 content 仍序列化成純字串，文字訊息維持零拷貝；
    /// 有圖時才改寫成 OpenAI 的多模態陣列。
    #[serde(skip)]
    圖片: Vec<String>,
}

/// 手寫 Serialize：只有「帶圖片」的訊息才需要陣列形式，
/// 其餘路徑與原本的 derive 完全相同，不會拖慢或複製文字。
impl serde::Serialize for Message<'_> {
    fn serialize<S: serde::Serializer>(&self, 序列化器: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut 物件 = 序列化器.serialize_map(None)?;
        物件.serialize_entry("role", &self.role)?;
        if self.圖片.is_empty() {
            if let Some(內容) = &self.content {
                物件.serialize_entry("content", 內容)?;
            }
        } else {
            let mut 片段: Vec<Value> = Vec::with_capacity(self.圖片.len() + 1);
            if let Some(內容) = &self.content {
                if !內容.trim().is_empty() {
                    片段.push(serde_json::json!({ "type": "text", "text": 內容 }));
                }
            }
            for 網址 in &self.圖片 {
                片段.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": { "url": 網址 }
                }));
            }
            物件.serialize_entry("content", &片段)?;
        }
        if let Some(呼叫) = &self.tool_calls {
            物件.serialize_entry("tool_calls", 呼叫)?;
        }
        if let Some(編號) = &self.tool_call_id {
            物件.serialize_entry("tool_call_id", 編號)?;
        }
        物件.end()
    }
}

impl<'q> Message<'q> {
    fn 起會(角色: impl Into<Cow<'q, str>>, 內容: impl Into<Cow<'q, str>>) -> Self {
        Self {
            role: 角色.into(),
            content: Some(內容.into()),
            tool_calls: None,
            tool_call_id: None,
            圖片: Vec::new(),
        }
    }

    /// 附圖的訊息：文字可為空，只要有圖就成立
    fn 帶圖(角色: impl Into<Cow<'q, str>>, 內容: impl Into<Cow<'q, str>>, 圖片: Vec<String>) -> Self {
        Self {
            role: 角色.into(),
            content: Some(內容.into()),
            tool_calls: None,
            tool_call_id: None,
            圖片,
        }
    }

    /// 拆成可存檔的純量欄位（供 sessions.json 持久化用）。
    /// 圖片刻意不存：一張截圖的 base64 就上 MB，存進去會讓 sessions.json 迅速爆掉；
    /// 重新載入後圖片消失，但文字內容與對話脈絡都還在。
    pub(crate) fn 拆存檔(&self) -> (String, Option<String>, Option<serde_json::Value>, Option<String>) {
        (
            self.role.to_string(),
            self.content.as_ref().map(|c| c.to_string()),
            self.tool_calls
                .as_ref()
                .and_then(|t| serde_json::to_value(t).ok()),
            self.tool_call_id.clone(),
        )
    }

    /// 由存檔欄位重建（全為 Owned，故為 'static）
    pub(crate) fn 由存檔(
        role: String,
        content: Option<String>,
        tool_calls: Option<serde_json::Value>,
        tool_call_id: Option<String>,
    ) -> Message<'static> {
        Message {
            role: Cow::Owned(role),
            content: content.map(Cow::Owned),
            tool_calls: tool_calls.and_then(|v| serde_json::from_value(v).ok()),
            tool_call_id,
            圖片: Vec::new(),
        }
    }

    /// 關鍵轉換方法：當這輪對話結束，需要把借用自網路緩衝區的臨時訊息，
    /// 轉化為擁有獨立所有權的 'static 訊息，才能安全存入永久的 `上下文` Vec 中
    fn 轉為永久所有權(self) -> Message<'static> {
        Message {
            role: Cow::Owned(self.role.into_owned()),
            content: self.content.map(|c| Cow::Owned(c.into_owned())),
            tool_calls: self.tool_calls,
            tool_call_id: self.tool_call_id,
            圖片: self.圖片,
        }
    }
}

#[derive(Deserialize, Debug)]
struct 對話響應<'q> {
    #[serde(borrow)]
    choices: Vec<Choice<'q>>,
}

#[derive(Deserialize, Debug)]
struct Choice<'q> {
    #[serde(borrow, rename = "message")]
    訊息: Message<'q>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct ToolCall {
    id: String,
    #[serde(rename = "type")]
    call_type: String,
    function: FunctionCall,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct FunctionCall {
    name: String,
    arguments: String,
}

// ================= 後端選擇 =================

/// Podman 沙箱掛載來源（容器內的 /app）；可用 config.json 的 evidence_path 或 AI_EVIDENCE_PATH 覆寫。
/// GUI 切換磁碟／目錄後由 adapter 的覆寫值優先，故委派給 `證據路徑現值()`。
pub(crate) fn 證據路徑() -> String {
    adapter::證據路徑現值()
}

/// 優先順序：命令列第一個參數 > AI_BACKEND > config.json 的 backend > 預設 generic
pub(crate) fn 讀取後端種類() -> 後端種類 {
    // 只取「非旗標」的第一個位置參數；--cli、--help 這類開頭 -- 的一律略過，
    // 否則 GUI 模式或帶旗標啟動時會把旗標誤認成後端名稱。
    let 指定 = std::env::args()
        .skip(1)
        .find(|a| !a.starts_with("--"))
        .unwrap_or_else(|| adapter::設定值("", "backend", "AI_BACKEND", "generic"));

    // 舊用法 `--cli ollama`：名字已經併進通用，順手指定供應商
    if let Some(供應商) = 後端種類::舊名轉供應商(&指定) {
        adapter::設值("", "generic_provider", 供應商);
    }

    match 後端種類::解析(&指定) {
        Some(種類) => 種類,
        None => {
            eprintln!(
                "未知後端 '{}'，可用：{}；已改用 generic",
                指定,
                後端種類::選單()
            );
            後端種類::通用
        }
    }
}

fn 印出後端資訊(適配器: &dyn 後端適配器) {
    println!("[系統] 後端: {} | 格式: {}", 適配器.名稱(), 適配器.格式());
    println!("[系統] 端點: {}", 適配器.端點());
    println!("[系統] 模型: {}", 適配器.模型());
    println!("[系統] 工具請求: {}", 適配器.工具設定().狀態());
}

/// 統計上下文中殘留的工具訊息，切換為純文字模式時用來提醒
fn 工具痕跡數(上下文: &[Message<'static>]) -> usize {
    上下文
        .iter()
        .filter(|m| {
            m.role == "tool" || m.tool_call_id.is_some() || m.tool_calls.is_some()
        })
        .count()
}

// ================= 進入點 =================

fn main() -> 結局<()> {
    // 舊版的 openrouter／ollama／lmstudio 設定要先搬進 providers，否則升級後第一次啟動會找不到後端。
    adapter::遷移舊後端();
    let 環境降級提示 = adapter::自動探測並降級環境();
if let Some(ref 提示) = 環境降級提示 {
    // CLI 模式或終端機啟動時直接印出提示
    eprintln!("{}", 提示);
}

    // 預設啟動圖形介面；加 --cli 回到原本的命令列模式。
    // eframe::run_native 會接管主執行緒，所以 main 必須是同步函式，
    // async 的運行時交給 GUI 的背景工作執行緒（見 gui.rs）或 CLI 自建。
    if !std::env::args().any(|a| a == "--cli") {
        return gui::啟動();
    }
    let 執行器 = tokio::runtime::Runtime::new()?;
    let _ =執行器.block_on(命令列模式());
    adapter::遷移舊後端();

    let 結果 = if !std::env::args().any(|a| a == "--cli") {
        gui::啟動()
    } else {
        let 執行器 = tokio::runtime::Runtime::new()?;
        執行器.block_on(命令列模式())
    };

    // 無論是關閉 GUI 視窗還是 CLI 輸入「跑路」，結束前一律自動關閉本機引擎並釋放顯存
    adapter::關閉本機引擎();
    結果
}

/// 命令列對話迴圈
async fn 命令列模式() -> 結局<()> {
    let 用戶 = Client::new();
    let 證據路徑 = 證據路徑();
    let mut 上下文: Vec<Message<'static>> = Vec::new();
    // 「圖 <路徑>」先存起來，下一則訊息一起送出
    let mut 待送圖片: Vec<String> = Vec::new();
    let mut 適配器 = 建立適配器(讀取後端種類())?;
    // auto 模式會向後端查一次模型能力（Ollama 用 /api/show）
    adapter::預備工具能力(&用戶, &mut *適配器).await;

    println!("=== 馭笈 · 多後端統一適配器 · 零拷貝沙箱代理 ===");
    印出後端資訊(&*適配器);
    println!("(輸入 '跑路' 或 '滾木' 離開程式)");
    println!("指令: '後端 <{}>' · '供應商 <名稱>'（切換通用供應商）· '模型 <名稱>' · '工具 on|off|auto|重探' · '搜索 <關鍵字>' · '診斷' · '清空' · '後端' 查看現況", 後端種類::選單());

    loop {

        print!("\n尔言:\n");
        std::io::stdout().flush()?;
        let mut 輸入 = String::new();
        std::io::stdin().read_line(&mut 輸入)?;
        let 提示詞 = 輸入.trim();

        if 提示詞.is_empty() || 提示詞 == "跑路" || 提示詞 == "滾木" {
            break;
        }
        // ---- REPL 控制指令 ----
        if 提示詞 == "後端" || 提示詞 == "工具" {
            印出後端資訊(&*適配器);
            continue;
        }
        if 提示詞 == "供應商" {
            let 清單 = adapter::通用供應商清單();
            println!("可用供應商：{}", if 清單.is_empty() { "（config.json 尚無 providers）".to_string() } else { 清單.join(" | ") });
            continue;
        }
        if let Some(名) = 提示詞.strip_prefix("供應商 ") {
            let 名 = 名.trim();
            let 清單 = adapter::通用供應商清單();
            if 名.is_empty() {
                println!("可用供應商：{}", if 清單.is_empty() { "（config.json 尚無 providers）".to_string() } else { 清單.join(" | ") });
            } else if !清單.iter().any(|s| s == 名) {
                eprintln!("找不到供應商 '{}'；可用：{}", 名, 清單.join(" | "));
            } else {
                adapter::設值("", "generic_provider", 名);
                match adapter::建立適配器(後端種類::通用) {
                    Ok(新) => {
                        適配器 = 新;
                        adapter::預備工具能力(&用戶, &mut *適配器).await;
                        印出後端資訊(&*適配器);
                    }
                    Err(e) => eprintln!("[錯誤] {}", e),
                }
            }
            continue;
        }
        if let Some(名) = 提示詞.strip_prefix("後端 ") {
            match 後端種類::解析(名) {
                Some(種類) => match 建立適配器(種類) {
                    Ok(新適配器) => {
                        適配器 = 新適配器;
                        adapter::預備工具能力(&用戶, &mut *適配器).await;
                        印出後端資訊(&*適配器);
                    }
                    Err(e) => eprintln!("[錯誤]根本就沒有這樣的後端: {}", e),
                },
                None => eprintln!("可用後端：{}", 後端種類::選單()),
            }
            continue;
        }
        if let Some(名) = 提示詞.strip_prefix("模型 ") {
            if 名.trim().is_empty() {
                eprintln!("根本就沒有這樣的模型名稱，但名稱格式有:qwen2.5vl:7b");
            } else {
                適配器.改模型(名.trim().to_string());
                adapter::重探工具能力(&用戶, &mut *適配器).await;
                println!("[系統] 模型已設為 {} | 工具請求: {}", 適配器.模型(), 適配器.工具設定().狀態());
            }
            continue;
        }
        if 提示詞 == "清空" {
            let 筆數 = 上下文.len();
            上下文.clear();
            println!("[系統] 已清空 {} 則對話紀錄", 筆數);
            continue;
        }
        if let Some(內容) = 提示詞.strip_prefix("測工具 ") {
            if let Some((名, 參)) = 內容.split_once(' ') {
                let 結果 = adapter::執行工具(&用戶, 名, 參, &證據路徑).await;
                println!("[工具直測 {}] {}", 名, 結果.trim());
            } else {
                eprintln!("用法：測工具 <名稱> <JSON參數>");
            }
            continue;
        }

        if 提示詞.trim() == "診斷" {
            println!("{}", adapter::診斷報告().await);
            continue;
        }
        // 附圖：圖 <路徑>，下一次送出時一併帶上（GUI 用 Ctrl+V／拖放，這裡給命令列用）
        if let Some(路徑) = 提示詞.strip_prefix("圖 ") {
            let 路徑 = 路徑.trim();
            match std::fs::read(路徑) {
                Ok(位元) => match adapter::圖片資料網址(&位元) {
                    Some(網址) => {
                        待送圖片.push(網址);
                        println!(
                            "[系統] 已附加圖片 {}（待送 {} 張）",
                            路徑,
                            待送圖片.len()
                        );
                    }
                    None => eprintln!("[錯誤] {} 不是支援的圖片格式（PNG／JPEG／GIF／WebP）", 路徑),
                },
                Err(e) => eprintln!("[錯誤] 讀取 {} 失敗：{}", 路徑, e),
            }
            continue;
        }
        if 提示詞 == "清除圖片" {
            let 張數 = 待送圖片.len();
            待送圖片.clear();
            println!("[系統] 已清除 {} 張待送圖片", 張數);
            continue;
        }
        if let Some(查詢) = 提示詞.strip_prefix("搜索 ").or_else(|| 提示詞.strip_prefix("搜尋 ")) {
            if 查詢.trim().is_empty() {
                eprintln!("用法：搜索 <關鍵字>");
            } else {
                match adapter::執行網頁搜索(&用戶, 查詢.trim(), 5).await {
                    Ok(文) => println!("搜索結果：\n{}", 文),
                    Err(e) => eprintln!("[搜索失敗] {}", e),
                }
            }
            continue;
        }
        if 提示詞 == "工具 重探" {
            adapter::重探工具能力(&用戶, &mut *適配器).await;
            println!("[系統] 工具請求: {}", 適配器.工具設定().狀態());
            continue;
        }
        if let Some(值) = 提示詞.strip_prefix("工具 ") {
            match 工具策略::解析(值) {
                Some(策略) => {
                    適配器.設工具策略(策略);
                    adapter::預備工具能力(&用戶, &mut *適配器).await;
                    println!("[系統] 工具請求: {}", 適配器.工具設定().狀態());
                    if !適配器.送出工具() && 工具痕跡數(&上下文) > 0 {
                        println!(
                            "[提示] 上下文仍有 {} 則工具訊息（送出前會自動過濾）；建議輸入「清空」重開對話",
                            工具痕跡數(&上下文)
                        );
                    }
                }
                None => eprintln!("用法：工具 on | off | auto | 重探"),
            }
            continue;
        }

        if 待送圖片.is_empty() {
            上下文.push(Message::起會("user", 提示詞.to_string()));
        } else {
            let 圖片 = std::mem::take(&mut 待送圖片);
            println!("[系統] 隨訊息送出 {} 張圖片", 圖片.len());
            上下文.push(Message::帶圖("user", 提示詞.to_string(), 圖片));
        }

        // Agent 內部迴圈

            let 利器 = adapter::建立工具清單(適配器.種類());
            // 模型識別字由適配器決定；tools 一律先給，是否真的送出由傳輸層依工具策略把關
            const 最大工具步數: usize = 6;
            for 第幾步 in 0..=最大工具步數 {
                let 請求資訊 = 對話請求 {
                    model: Cow::Borrowed(適配器.模型()),
                    messages: &上下文,
                    tools: Some(&利器),
                };

                match adapter::寄柬(&用戶, &*適配器, &請求資訊).await {
                    Ok(正規化緩衝區) => {
                        let 響應: 對話響應 = match serde_json::from_slice(&正規化緩衝區) {
                            Ok(r) => r,
                            Err(e) => {
                                eprintln!(
                                    "[解析錯誤] JSON 反序列化失敗: {}\n原始回傳: {}",
                                    e,
                                    String::from_utf8_lossy(&正規化緩衝區)
                                );
                                上下文.pop();
                                break;
                            }
                        };

                        let Some(首選) = 響應.choices.into_iter().next() else {
                            println!("[警告] {} 未回傳任何有效選項", 適配器.名稱());
                            break;
                        };
                        let 模型訊息 = 首選.訊息;
                        let 允許工具 = 適配器.送出工具();
                        
                        if let Some(工具集) = 模型訊息.tool_calls.as_ref().filter(|組| 允許工具 && !組.is_empty()) {
                            上下文.push(模型訊息.clone().轉為永久所有權());

                            for 工具 in 工具集 {
                                println!("[系統] {} 請求執行工具: {}", 適配器.名稱(), 工具.function.name);
                                let 執行結果 = adapter::執行工具(
                                    &用戶,
                                    &工具.function.name,
                                    &工具.function.arguments,
                                    &證據路徑,
                                ).await;
                                println!("[工具回報] {}", 執行結果.trim());
                                let 工具回覆 = Message {
                                    role: Cow::Borrowed("tool"),
                                    content: Some(Cow::Owned(執行結果)),
                                    tool_calls: None,
                                    tool_call_id: Some(工具.id.clone()),
                                    圖片: Vec::new(),
                                };
                                上下文.push(工具回覆);
                            }

                            // 4. 在執行完工具準備進入下一輪前，檢查是否已達最大步數上限
                            if 第幾步 == 最大工具步數 {
                                println!("[系統熔斷] 模型連續呼叫工具超過 {} 次，已強制中斷迴圈。", 最大工具步數);
                                break;
                            }
                            continue;
                        }

                        if let Some(內容) = &模型訊息.content {
                            println!("模型:\n{}", 內容);
                        }
                        if 模型訊息.tool_calls.is_some() && !允許工具 {
                            println!("[提示] 工具呼叫已停用，忽略模型回傳的 tool_calls（純文字模式）");
                        }

                        上下文.push(模型訊息.轉為永久所有權());
                        break;
                    }
                    Err(e) => {
                        println!("[錯誤] 請求失敗: {}", e);
                        上下文.pop();
                        break;
                    }
                }
            }
    }
    Ok(())
}

