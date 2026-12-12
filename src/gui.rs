//! ==================================================================
//! 圖形介面層：同步 `UI` 與非同步後端的橋接
//! ==================================================================
//! egui 是「立即模式」GUI：`update()` 由主執行緒每幀呼叫，本身是同步函式。
//! 若直接在 `update()` 裡 `.await` 或 `block_on()`，等網路時視窗會整個人凍住，
//! 連「載入中」的圓圈都畫不出來。
//!
//! 解法：把「等待」交給另一條執行緒。
//!
//!   [UI 執行緒 - 同步]  --指令(mpsc)-->  [背景工作執行緒 - tokio]
//!   [UI 執行緒 - 同步]  <--回報(mpsc)--  [背景工作執行緒 - tokio]
//!                      <-- request_repaint() --- (有新訊息時叫 UI 醒來)
//!
//! 關鍵設計：適配器、上下文、reqwest庫的Client，皆「在背景執行緒內部」建立，
//! 從來沒有跨執行緒移動，因此：
//!   * `Box<dyn 後端適配器>` 不需要加 `Send` 約束
//!   * `對話請求<'q>` 的借用不必改成 `'static`
//!   * 原本 CLI 的 agent 迴圈幾乎可以原樣重用

use eframe::egui;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

// ==============================
// 工作目錄瀏覽（切換磁碟與任意子目錄）
// ==============================

/// 列出可用磁碟代號（C:、D:…）。Windows 走 GetLogicalDrives，
/// 比逐碟探測快且不會因光碟機／網路磁碟而卡住。
fn 可用磁碟() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        unsafe extern "system" {
            fn GetLogicalDrives() -> u32;
        }
        let 遮罩 = unsafe { GetLogicalDrives() };
        if 遮罩 != 0 {
            return (0u32..26)
                .filter(|i| 遮罩 & (1 << i) != 0)
                .map(|i| format!("{}:", (b'A' + i as u8) as char))
                .collect();
        }
        vec!["C:".to_string()]
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec!["/".to_string()]
    }
}

/// 列出目錄下的子目錄（已排序）。系統保留目錄與隱藏項不顯示，避免誤入而權限不足。
fn 列出子目錄(路徑: &str) -> Vec<String> {
    let mut 清單: Vec<String> = std::fs::read_dir(路徑)
        .map(|讀| {
            讀.flatten()
                .filter(|項| 項.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|項| 項.file_name().to_string_lossy().to_string())
                .filter(|名| {
                    !名.starts_with('.')
                        && !名.starts_with('$')
                        && 名 != "System Volume Information"
                })
                .collect()
        })
        .unwrap_or_default();
    清單.sort_by_key(|名| 名.to_lowercase());
    清單
}

/// 上一層；碟根（C:/）維持不變
fn 上層目錄(路徑: &str) -> String {
    let 修剪 = 路徑.trim_end_matches('/');
    if 修剪.len() <= 2 {
        return format!("{}/", 修剪);
    }
    match 修剪.rfind('/') {
        Some(2) => 修剪[..3].to_string(),
        Some(位置) => 修剪[..位置].to_string(),
        None => 修剪.to_string(),
    }
}

/// 把使用者輸入的路徑正規化：反斜線轉正斜線、碟符轉大寫、碟根補斜線、去掉尾端多餘斜線
fn 正規目錄(輸入: &str) -> String {
    let p = 輸入.trim().replace('\\', "/");
    if p.is_empty() {
        return p;
    }
    // 碟符統一大寫，避免 c:\ 與 C:/ 顯示不一致
    let p = if p.len() >= 2 && p.as_bytes()[1] == b':' {
        let 大寫 = p.as_bytes()[0].to_ascii_uppercase() as char;
        let mut 字串 = p.clone();
        字串.replace_range(0..1, &大寫.to_string());
        字串
    } else {
        p
    };
    // C: 這種只有碟符的寫法，補成 C:/
    if p.len() == 2 && p.as_bytes()[1] == b':' {
        return format!("{}/", p);
    }
    // 碟根（C:/）保留結尾斜線，否則 read_dir("C:") 會讀成該碟的當前目錄
    if p.len() == 3 && p.as_bytes()[1] == b':' && p.ends_with('/') {
        return p;
    }
    if p.len() > 1 {
        p.trim_end_matches('/').to_string()
    } else {
        p
    }
}

/// 讀取目前線程的常駐記憶體（Working Set, MB）。
/// Windows 用 tasklist，Linux 用 /proc/self/status，皆為零外部依賴。
#[allow(non_snake_case)]
fn 目前記憶體MB() -> String {
    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        let pid = std::process::id();
        if let Ok(輸出) = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {}", pid), "/FO", "CSV", "/NH"])
            .output()
        {
            let 文字 = String::from_utf8_lossy(&輸出.stdout);
            // 抓最後一組雙引號內的字串（例如 "12,456 K"），不會被千分位逗號切斷
            if let Some(欄) = 文字.trim().strip_suffix('"').and_then(|s| s.rsplit('"').next()) {
                let 數字: String = 欄.chars().filter(|c| c.is_ascii_digit()).collect();
                if let Ok(kb) = 數字.parse::<f64>() {
                    return format!("{:.1} MB", kb / 1024.0);
                }
            }
        }
        "無法讀取".to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(狀態) = std::fs::read_to_string("/proc/self/status") {
            for 行 in 狀態.lines() {
                if 行.starts_with("VmRSS:") {
                    if let Some(kb) = 行.split_whitespace().nth(1) {
                        if let Ok(kb) = kb.parse::<f64>() {
                            return format!("{:.1} MB", kb / 1024.0);
                        }
                    }
                }
            }
        }
        "無法讀取".to_string()
    }
}

use crate::adapter::{self, 後端種類, 後端適配器, 工具策略};
use crate::{結局, 對話請求, 對話響應, Message, 讀取後端種類};

const 最大工具步數: usize = 5;

/// 單張圖片的容量上限。超過多半是整頁截圖，base64 之後會把上下文撐爆，
/// 也容易讓後端回 413。
const 圖片上限位元組: usize = 4 * 1024 * 1024;

// ==============================
// 多模態：待送出的圖片附件
// ==============================

/// 一張待送出的圖片。`資料網址` 直接塞進 OpenAI 的 image_url，
/// 縮圖只存在記憶體裡供介面預覽，不會進請求。
struct 圖片附件 {
    名稱: String,
    資料網址: String,
    縮圖: Option<egui::TextureHandle>,
}

impl 圖片附件 {
    /// 由原始位元組建立；格式靠 magic number 判斷，不看副檔名（改名過的檔案也能用）
    fn 由位元組(名稱: &str, 位元: &[u8], ctx: &egui::Context) -> Result<Self, String> {
        if 位元.is_empty() {
            return Err(format!("{} 是空檔案", 名稱));
        }
        if 位元.len() > 圖片上限位元組 {
            return Err(format!(
                "{} 有 {:.1} MB，超過 4 MB 上限；請先裁切或壓縮",
                名稱,
                位元.len() as f64 / 1048576.0
            ));
        }
        let 資料網址 = adapter::圖片資料網址(位元).ok_or_else(|| {
            format!("{} 不是支援的圖片格式（PNG／JPEG／GIF／WebP）", 名稱)
        })?;
        Ok(Self {
            名稱: 名稱.to_string(),
            資料網址,
            縮圖: Self::建縮圖(位元, ctx),
        })
    }

    /// 從剪貼簿的 RGBA 原始像素編成 PNG（剪貼簿不會給你現成的 PNG）
    fn 由rgba(
        寬: usize,
        高: usize,
        像素: &[u8],
        ctx: &egui::Context,
    ) -> Result<Self, String> {
        use image::ImageEncoder;
        let mut 緩衝 = Vec::new();
        image::codecs::png::PngEncoder::new(&mut 緩衝)
            .write_image(像素, 寬 as u32, 高 as u32, image::ExtendedColorType::Rgba8)
            .map_err(|e| format!("剪貼簿圖片編碼失敗：{}", e))?;
        Self::由位元組("剪貼簿.png", &緩衝, ctx)
    }

    fn 建縮圖(位元: &[u8], ctx: &egui::Context) -> Option<egui::TextureHandle> {
        let 圖 = image::load_from_memory(位元).ok()?;
        let 縮 = 圖.thumbnail(96, 96).to_rgba8();
        let 尺寸 = [縮.width() as usize, 縮.height() as usize];
        let 顏色 = egui::ColorImage::from_rgba_unmultiplied(尺寸, 縮.as_raw());
        Some(ctx.load_texture(
            format!("縮圖-{}", 位元.len()),
            顏色,
            egui::TextureOptions::LINEAR,
        ))
    }
}

/// 讀剪貼簿裡的圖片。沒有圖片就回 None（此時讓 egui 照常貼上文字）。
fn 剪貼簿圖片(ctx: &egui::Context) -> Option<圖片附件> {
    let mut 剪貼 = arboard::Clipboard::new().ok()?;
    let 圖 = 剪貼.get_image().ok()?;
    圖片附件::由rgba(圖.width, 圖.height, &圖.bytes, ctx).ok()
}

// ==============================
// 外觀：全域主題與單則訊息樣式
// ==============================

fn 混色(底: egui::Color32, 上: egui::Color32, 比例: f32) -> egui::Color32 {
    let 比例 = 比例.clamp(0.0, 1.0);
    let 取 = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * 比例) as u8;
    egui::Color32::from_rgb(
        取(底.r(), 上.r()),
        取(底.g(), 上.g()),
        取(底.b(), 上.b()),
    )
}

fn 色轉字(色: egui::Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", 色.r(), 色.g(), 色.b())
}

fn 字轉色(字: &str) -> Option<egui::Color32> {
    let 十六 = 字.trim().trim_start_matches('#');
    if 十六.len() != 6 {
        return None;
    }
    let 值 = u32::from_str_radix(十六, 16).ok()?;
    Some(egui::Color32::from_rgb(
        ((值 >> 16) & 0xff) as u8,
        ((值 >> 8) & 0xff) as u8,
        (值 & 0xff) as u8,
    ))
}

/// 全域配色。原本只有「白底黑字／黑底白字」兩種，這裡讓背景、面板、文字、
/// 強調色與陰影都能調，並且會寫回 config.json。
#[derive(Clone, Copy, PartialEq)]
struct 外觀設定 {
    背景: egui::Color32,
    面板: egui::Color32,
    文字: egui::Color32,
    強調: egui::Color32,
    陰影: bool,
}

impl Default for 外觀設定 {
    fn default() -> Self {
        // 預設把純黑換成偏藍的深灰，長時間盯著比較不刺眼
        Self {
            背景: egui::Color32::from_rgb(0x12, 0x14, 0x1a),
            面板: egui::Color32::from_rgb(0x1b, 0x1f, 0x27),
            文字: egui::Color32::from_rgb(0xe6, 0xe8, 0xee),
            強調: egui::Color32::from_rgb(0x4a, 0x9e, 0xff),
            陰影: true,
        }
    }
}

impl 外觀設定 {
    fn 深色系(&self) -> bool {
        (self.背景.r() as u32 + self.背景.g() as u32 + self.背景.b() as u32) < 384
    }

    fn 轉視覺(&self) -> egui::Visuals {
        let 深 = self.深色系();
        let mut v = if 深 {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        v.panel_fill = self.背景;
        v.window_fill = self.面板;
        v.extreme_bg_color = self.面板;
        v.faint_bg_color = 混色(self.背景, self.文字, 0.06);
        v.override_text_color = Some(self.文字);
        v.hyperlink_color = self.強調;
        // 選取時的藍底：用強調色壓暗一點，字才看得清楚
        v.selection.bg_fill = 混色(self.背景, self.強調, 0.55);
        v.selection.stroke = egui::Stroke::new(1.0, self.強調);

        v.widgets.noninteractive.bg_fill = self.面板;
        v.widgets.noninteractive.fg_stroke.color = self.文字;
        v.widgets.inactive.weak_bg_fill = 混色(self.背景, self.文字, 0.07);
        v.widgets.inactive.bg_fill = 混色(self.背景, self.文字, 0.12);
        v.widgets.hovered.weak_bg_fill = 混色(self.背景, self.強調, 0.22);
        v.widgets.hovered.bg_fill = 混色(self.背景, self.強調, 0.32);
        v.widgets.active.bg_fill = 混色(self.背景, self.強調, 0.48);
        v.widgets.active.weak_bg_fill = 混色(self.背景, self.強調, 0.40);

        let 影 = if self.陰影 {
            egui::epaint::Shadow {
                offset: [0, 5],
                blur: 20,
                spread: 0,
                color: egui::Color32::from_black_alpha(if 深 { 150 } else { 60 }),
            }
        } else {
            egui::epaint::Shadow::NONE
        };
        v.window_shadow = 影;
        v.popup_shadow = 影;
        v
    }

    /// 讀 config.json 的 appearance 節點；沒存過就用預設
    fn 讀取() -> Self {
        let 預設 = Self::default();
        let 讀 = |鍵: &str, 原: egui::Color32| {
            let 字 = adapter::設定值("appearance", 鍵, "", "");
            字轉色(&字).unwrap_or(原)
        };
        Self {
            背景: 讀("bg", 預設.背景),
            面板: 讀("panel", 預設.面板),
            文字: 讀("text", 預設.文字),
            強調: 讀("accent", 預設.強調),
            陰影: adapter::設定值("appearance", "shadow", "", "1") != "0",
        }
    }

    fn 存檔(&self) {
        adapter::設值("appearance", "bg", &色轉字(self.背景));
        adapter::設值("appearance", "panel", &色轉字(self.面板));
        adapter::設值("appearance", "text", &色轉字(self.文字));
        adapter::設值("appearance", "accent", &色轉字(self.強調));
        adapter::設值("appearance", "shadow", if self.陰影 { "1" } else { "0" });
    }
}

/// 單則訊息的額外樣式（選取後從浮動列指定）
#[derive(Clone, Copy, Default)]
struct 訊息樣式 {
    顏色: Option<egui::Color32>,
    陰影: bool,
}

/// 浮動列上的色票
const 色票: [(&str, egui::Color32); 6] = [
    ("紅", egui::Color32::from_rgb(0xff, 0x7b, 0x72)),
    ("橙", egui::Color32::from_rgb(0xff, 0xa9, 0x4d)),
    ("黃", egui::Color32::from_rgb(0xff, 0xd9, 0x3d)),
    ("綠", egui::Color32::from_rgb(0x5a, 0xd6, 0x8a)),
    ("藍", egui::Color32::from_rgb(0x5a, 0xb8, 0xff)),
    ("紫", egui::Color32::from_rgb(0xc0, 0x8c, 0xff)),
];

enum 指令 {
    /// 文字 + 圖片資料網址（data:image/...;base64,...）
    對話(String, Vec<String>),
    切換後端(後端種類),
    改模型(String),
    設工具(工具策略),
    設系統提示詞(String),
    追加談資(String),
    重寫談資(String),
    切換會話(usize),
    新會話(String),
    刪除會話(usize),
    直接搜索(String, u32),
    清空,
}

enum 回報 {
    /// 追加一行到聊天記錄
    一行(String),
    /// 更新上方狀態列
    狀態(String),
    /// 是否正在等待模型（控制輸入框與 spinner）
    勞形(bool),
    /// 同步會話清單與目前索引（名稱, 目前）
    會話清單(Vec<String>, usize),
}

fn 推送(送: &Sender<回報>, 上下文: &egui::Context, 訊息: 回報) {
    let _ = 送.send(訊息);
    // 背景執行緒不能直接改畫面，只能「請求下一幀重繪」
    上下文.request_repaint();
}

fn 狀態文字(適配器: &dyn 後端適配器) -> String {
    format!(
        "{} ｜ {} ｜ 工具：{}",
        適配器.名稱(),
        適配器.模型(),
        適配器.工具設定().狀態()
    )
}

fn 工具名稱(策略: 工具策略) -> &'static str {
    match 策略 {
        工具策略::開啟 => "on",
        工具策略::關閉 => "off",
        工具策略::自動 => "auto",
    }
}

/// 工具清单：萬用工具（模型自主搜尋／執行）+ 後端專屬服務工具
fn 建立利器(種類: 後端種類) -> Vec<Value> {
    adapter::建立工具清單(種類)
}

/// egui 內建字型不含中文字，直接載入 Windows 系統字型。
/// 回傳實際採用的路徑，方便在介面上顯示。
fn 載入中文字型(ctx: &egui::Context) -> String {
    // 優先選單一 TTF（可變字重檔），TTC 字型集合往後放
    let 候選 = [
        "C:/Windows/Fonts/mingliu.ttc",
        "C:/Windows/Fonts/simkai.ttf",
        "C:/Windows/Fonts/simsun.ttc",          
        "C:/Windows/Fonts/NotoSansTC-VF.ttf",
        "C:/Windows/Fonts/msjh.ttc",
        "C:/Windows/Fonts/msyh.ttc",
        
    ];
    for 路徑 in 候選 {
        let Ok(位元組) = std::fs::read(路徑) else {
            continue;
        };
        let mut 定義 = egui::FontDefinitions::default();
        定義.font_data.insert(
            "chinese".to_owned(),
            Arc::new(egui::FontData::from_owned(位元組).tweak(egui::FontTweak { scale: 1.45, y_offset_factor: -0.08, ..Default::default() })),
        );
        if let Some(家族) = 定義.families.get_mut(&egui::FontFamily::Proportional) {
            家族.insert(0, "chinese".to_owned());
        }
        if let Some(家族) = 定義.families.get_mut(&egui::FontFamily::Monospace) {
            家族.push("chinese".to_owned());
        }
        ctx.set_fonts(定義);
        return 路徑.to_string();
    }
    "內建字型（找不到系統中文字型，中文可能顯示為方塊）".to_string()
}

// ===================================
// 背景工作執行緒，所有 async 皆存在於此
// ===================================

/// 一段獨立會話：各自的對話上下文與談資，切換時互不干擾。
struct 會話 {
    名稱: String,
    訊息: Vec<Message<'static>>,
    談資: String,
}

impl 會話 {
    fn 新(名稱: impl Into<String>) -> Self {
        Self { 名稱: 名稱.into(), 訊息: Vec::new(), 談資: String::new() }
    }
}

/// 把談資包成 <shared_memory> 標籤，接在系統提示詞後方。
/// 業界慣例以該標籤界定「共享記憶」範圍，模型能辨識其為背景脈絡而非當前指令。
// ---- 會話持久化（可選，config 的 persist_sessions 控制）----
const 會話檔: &str = "sessions.json";

fn 是否持久化() -> bool {
    adapter::設定布林("", "persist_sessions", "AI_PERSIST_SESSIONS", false)
}

/// 存檔用的訊息鏡像：不含 Cow 借用，確保反序列化後能直接成為 'static。
#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct 訊息存檔 {
    role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_calls: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct 會話存檔 {
    名稱: String,
    訊息: Vec<訊息存檔>,
    談資: String,
    目前: bool,
}

fn 存會話(會話集: &[會話], 目前: usize) {
    if !是否持久化() {
        return;
    }
    let 資料: Vec<會話存檔> = 會話集
        .iter()
        .enumerate()
        .map(|(i, s)| 會話存檔 {
            名稱: s.名稱.clone(),
            訊息: s.訊息.iter().map(|m| {
                let (role, content, tool_calls, tool_call_id) = m.拆存檔();
                訊息存檔 { role, content, tool_calls, tool_call_id }
            }).collect(),
            談資: s.談資.clone(),
            目前: i == 目前,
        })
        .collect();
    if let Ok(文字) = serde_json::to_string_pretty(&資料) {
        let _ = std::fs::write(會話檔, 文字);
    }
}

fn 讀會話() -> Option<(Vec<會話>, usize)> {
    if !是否持久化() {
        return None;
    }
    let 文字 = std::fs::read_to_string(會話檔).ok()?;
    let 資料: Vec<會話存檔> = serde_json::from_str(&文字).ok()?;
    if 資料.is_empty() {
        return None;
    }
    let mut 目前 = 0;
    let 會話集: Vec<會話> = 資料
        .into_iter()
        .enumerate()
        .map(|(i, d)| {
            if d.目前 {
                目前 = i;
            }
            會話 {
                名稱: d.名稱,
                訊息: d.訊息.into_iter()
                    .map(|m| Message::由存檔(m.role, m.content, m.tool_calls, m.tool_call_id))
                    .collect(),
                談資: d.談資,
            }
        })
        .collect();
    Some((會話集, 目前))
}

/// 把會話集的名稱與目前索引送回 GUI 同步下拉／清單。
fn 同步會話清單(回報送: &Sender<回報>, ctx: &egui::Context, 會話集: &[會話], 目前: usize) {
    推送(回報送, ctx, 回報::會話清單(
        會話集.iter().map(|s| s.名稱.clone()).collect(),
        目前,
    ));
}

fn 組裝系統提示詞(系統提示詞: &str, 談資: &str) -> String {
    let 談資 = 談資.trim();
    if 談資.is_empty() {
        return 系統提示詞.to_string();
    }
    let 記憶 = format!("<shared_memory>\n{}\n</shared_memory>", 談資);
    if 系統提示詞.trim().is_empty() {
        記憶
    } else {
        format!("{}\n\n{}", 系統提示詞.trim_end(), 記憶)
    }
}

fn 啟動背景工作(指令收: Receiver<指令>, 回報送: Sender<回報>, 上下文: egui::Context) {
    std::thread::Builder::new()
        .name("ai-worker".into())
        .spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(r) => r,
                Err(e) => {
                    推送(&回報送, &上下文, 回報::一行(format!("[錯誤] 無法建立 tokio runtime：{}", e)));
                    return;
                }
            };

            let 用戶 = reqwest::Client::new();
            let mut 適配器 = match adapter::建立適配器(讀取後端種類()) {
                Ok(a) => a,
                Err(e) => {
                    推送(&回報送, &上下文, 回報::一行(format!("[錯誤] 無法建立適配器：{}", e)));
                    return;
                }
            };
            let (mut 會話集, mut 目前) = 讀會話()
                .unwrap_or_else(|| (vec![會話::新("預設會話")], 0));
            let 已恢復 = !會話集.is_empty() && 會話集.iter().any(|s| !s.訊息.is_empty() || !s.談資.is_empty());
            let mut 系統提示詞 = String::new();
            if let Err(e) = rt.block_on(adapter::確保本機引擎執行中(&*適配器)) {
                推送(&回報送, &上下文, 回報::一行(format!("[警告] {}", e)));
            }

            // 啟動時的能力探測也是異步，但在這裡用 block_on 完全沒問題，因為這條執行緒本來就專門負責等待，不是畫圖的主執行緒。
            rt.block_on(adapter::預備工具能力(&用戶, &mut *適配器));

            推送(&回報送, &上下文, 回報::狀態(狀態文字(&*適配器)));
            推送(&回報送, &上下文, 回報::一行("[系統] 背景工作執行緒已就緒".into()));
            if 已恢復 {
                推送(&回報送, &上下文, 回報::一行(format!(
                    "[會話] 已從 {} 恢復 {} 個會話", 會話檔, 會話集.len()
                )));
            } else if 是否持久化() {
                推送(&回報送, &上下文, 回報::一行(format!("[會話] 已啟用持久化，變更將寫入 {}", 會話檔)));
            }
            同步會話清單(&回報送, &上下文, &會話集, 目前);

            // recv() 會阻塞等待，不燒 CPU；UI 關掉後通道斷開，執行緒自然結束
            while let Ok(指令) = 指令收.recv() {
                rt.block_on(處理指令(
                    指令,
                    &mut 適配器,
                    &mut 會話集,
                    &mut 目前,
                    &mut 系統提示詞,
                    &用戶,
                    &回報送,
                    &上下文,
                ));
            }
        })
        .expect("無法啟動背景工作執行緒");
}

/// 一則指令，便是一個完整的 agent 回合（可能含多次工具呼叫）。
/// 邊運行邊回報，所以工具執行過程也能即時顯示在畫面上。
async fn 處理指令(
    指令: 指令,
    適配器: &mut Box<dyn 後端適配器>,
    會話集: &mut Vec<會話>,
    目前: &mut usize,
    系統提示詞: &mut String,
    用戶: &reqwest::Client,
    回報送: &Sender<回報>,
    ctx: &egui::Context,
) {
    match 指令 {
        指令::對話(文字, 圖片) => {
            推送(回報送, ctx, 回報::勞形(true));
            let 會話 = &mut 會話集[*目前];
            let 上下文 = &mut 會話.訊息;
            let 完整系統提示詞 = 組裝系統提示詞(系統提示詞, &會話.談資);
            if 圖片.is_empty() {
                上下文.push(Message::起會("user", 文字));
            } else {
                推送(
                    回報送,
                    ctx,
                    回報::一行(format!("[圖片] 已附上 {} 張，隨訊息送出", 圖片.len())),
                );
                上下文.push(Message::帶圖("user", 文字, 圖片));
            }

            let 利器 = 建立利器(適配器.種類());

            for 第幾步 in 0..=最大工具步數 {
                // 每次迴圈都重新從最新「上下文」組裝請求，模型才看得到上一步的工具結果
                let 請求訊息: Vec<Message<'_>> = if 完整系統提示詞.trim().is_empty() {
                    上下文.clone()
                } else {
                    let mut 暫時 = vec![Message::起會("system", 完整系統提示詞.as_str())];
                    暫時.extend(上下文.iter().cloned());
                    暫時
                };
                let 請求資訊 = 對話請求 {
                    model: Cow::Borrowed(適配器.模型()),
                    messages: &請求訊息,
                    tools: Some(&利器),
                };

                let 緩衝字段 = match adapter::寄柬(用戶, &**適配器, &請求資訊).await {
                    Ok(b) => b,
                    Err(e) => {
                        推送(回報送, ctx, 回報::一行(format!("[錯誤] 請求失敗：{}", e)));
                        上下文.pop();
                        break;
                    }
                };

                let 響應: 對話響應 = match serde_json::from_slice(&緩衝字段) {
                    Ok(r) => r,
                    Err(e) => {
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!(
                                "[解析錯誤] {}；原始回傳：{}",
                                e,
                                String::from_utf8_lossy(&緩衝字段)
                            )),
                        );
                        上下文.pop();
                        break;
                    }
                };

                let Some(首選) = 響應.choices.into_iter().next() else {
                    推送(回報送, ctx, 回報::一行("[警告] 模型未回傳任何選項".into()));
                    break;
                };
                let 模型訊息 = 首選.訊息;
                let 允許工具 = 適配器.送出工具();

                if let Some(工具集) = 模型訊息
                    .tool_calls
                    .as_ref()
                    .filter(|組| 允許工具 && !組.is_empty())
                {
                    上下文.push(模型訊息.clone().轉為永久所有權());
                    for 工具 in 工具集 {
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!("[工具] {}", 工具.function.name)),
                        );
                        let 執行結果 = adapter::執行工具(
                            用戶,
                            &工具.function.name,
                            &工具.function.arguments,
                            &adapter::證據路徑現值(),
                        ).await;
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!("[工具結果] {}", 執行結果.trim())),
                        );
                        上下文.push(Message {
                            role: Cow::Borrowed("tool"),
                            content: Some(Cow::Owned(執行結果)),
                            tool_calls: None,
                            tool_call_id: Some(工具.id.clone()),
                            圖片: Vec::new(),
                        });
                    }
                    if 第幾步 == 最大工具步數 {
                        推送(
                            回報送,
                            ctx,
                            回報::一行(format!("[熔斷] 連續工具呼叫超過 {} 次", 最大工具步數)),
                        );
                        break;
                    }
                    continue;
                }

                match &模型訊息.content {
                    Some(內容) if !內容.is_empty() => {
                        推送(回報送, ctx, 回報::一行(format!("模型：{}", 內容)));
                    }
                    _ => 推送(回報送, ctx, 回報::一行("[模型未回傳文字]".into())),
                }
                if 模型訊息.tool_calls.is_some() && !允許工具 {
                    推送(
                        回報送,
                        ctx,
                        回報::一行("[提示] 工具已停用，忽略模型回傳的 tool_calls".into()),
                    );
                }
                上下文.push(模型訊息.轉為永久所有權());
                break;
            }

            存會話(會話集, *目前);
            推送(回報送, ctx, 回報::勞形(false));
        }

        指令::切換後端(種類) => match adapter::建立適配器(種類) {
            Ok(新適配器) => {
                
                if let Err(e) = adapter::確保本機引擎執行中(&*新適配器).await {
                    推送(回報送, ctx, 回報::一行(format!("[警告] {}", e)));
                        }
                *適配器 = 新適配器;
                adapter::預備工具能力(用戶, &mut **適配器).await;
                會話集[*目前].訊息.clear();
                推送(
                    回報送,
                    ctx,
                    回報::一行(format!("[系統] 已切換至 {}，對話紀錄已清空", 適配器.名稱())),
                );
                推送(回報送, ctx, 回報::狀態(狀態文字(&**適配器)));
            }
            Err(e) => 推送(回報送, ctx, 回報::一行(format!("[錯誤] {}", e))),
        },

        指令::改模型(名稱) => {
            適配器.改模型(名稱);
            adapter::重探工具能力(用戶, &mut **適配器).await;
            推送(
                回報送,
                ctx,
                回報::一行(format!("[系統] 模型已設為 {}", 適配器.模型())),
            );
            推送(回報送, ctx, 回報::狀態(狀態文字(&**適配器)));
        }

        指令::設工具(策略) => {
            適配器.設工具策略(策略);
            adapter::預備工具能力(用戶, &mut **適配器).await;
            推送(回報送, ctx, 回報::狀態(狀態文字(&**適配器)));
        }

        指令::設系統提示詞(內容) => {
            *系統提示詞 = 內容.clone();
            let 摘要: String = 內容.chars().take(30).collect();
            let 尾巴 = if 內容.chars().count() > 30 { "…" } else { "" };
            推送(
                回報送,
                ctx,
                回報::一行(format!("[系統] 系統提示詞已更新：{}{}", 摘要, 尾巴)),
            );
        }

        指令::追加談資(內容) => {
            let 會話 = &mut 會話集[*目前];
            if !會話.談資.trim().is_empty() {
                會話.談資.push('\n');
            }
            會話.談資.push_str(內容.trim());
            let 字數 = 會話.談資.chars().count();
            推送(回報送, ctx, 回報::一行(format!(
                "[談資] 加以陟智（追加）→ 目前 {} 字，將以 <shared_memory> 注入系統提示詞", 字數
            )));
            存會話(會話集, *目前);
        }

        指令::重寫談資(內容) => {
            let 會話 = &mut 會話集[*目前];
            會話.談資 = 內容.trim().to_string();
            let 字數 = 會話.談資.chars().count();
            推送(回報送, ctx, 回報::一行(format!(
                "[談資] 筆走龍蛇（重寫）→ 目前 {} 字，將以 <shared_memory> 注入系統提示詞", 字數
            )));
            存會話(會話集, *目前);
        }

        指令::切換會話(索引) => {
            if 索引 < 會話集.len() {
                *目前 = 索引;
                推送(回報送, ctx, 回報::一行(format!(
                    "[會話] 已切換至「{}」（{} 則訊息，談資 {} 字）",
                    會話集[索引].名稱,
                    會話集[索引].訊息.len(),
                    會話集[索引].談資.chars().count()
                )));
                同步會話清單(回報送, ctx, 會話集, *目前);
                存會話(會話集, *目前);
            }
        }

        指令::新會話(名稱) => {
            let 名稱 = if 名稱.trim().is_empty() {
                format!("會話 {}", 會話集.len() + 1)
            } else {
                名稱.trim().to_string()
            };
            會話集.push(會話::新(名稱.clone()));
            *目前 = 會話集.len() - 1;
            推送(回報送, ctx, 回報::一行(format!("[會話] 已新增並切換至「{}」", 名稱)));
            同步會話清單(回報送, ctx, 會話集, *目前);
            存會話(會話集, *目前);
        }

        指令::刪除會話(索引) => {
            if 會話集.len() <= 1 {
                推送(回報送, ctx, 回報::一行("[會話] 至少需保留一個會話，無法刪除".into()));
            } else if 索引 < 會話集.len() {
                let 名稱 = 會話集.remove(索引).名稱;
                if *目前 >= 會話集.len() {
                    *目前 = 會話集.len() - 1;
                } else if *目前 > 索引 {
                    *目前 -= 1;
                }
                推送(回報送, ctx, 回報::一行(format!("[會話] 已刪除「{}」", 名稱)));
                同步會話清單(回報送, ctx, 會話集, *目前);
                存會話(會話集, *目前);
            }
        }

        指令::直接搜索(查詢, 筆數) => {
            match adapter::執行網頁搜索(用戶, &查詢, 筆數).await {
                Ok(文) => {
                    推送(回報送, ctx, 回報::一行(format!("[搜索] {}：\n{}", 查詢, 文)));
                }
                Err(e) => {
                    推送(回報送, ctx, 回報::一行(format!("[搜索失敗] {}", e)));
                }
            }
        }

        指令::清空 => {
            let 筆數 = 會話集[*目前].訊息.len();
            會話集[*目前].訊息.clear();
            推送(
                回報送,
                ctx,
                回報::一行(format!("[系統] 已清空 {} 則對話紀錄", 筆數)),
            );
        }
    }
}

// =======================
// 前景：egui 應用程式
// =======================

pub struct GuiApp {
    輸入框: String,
    /// 待送出圖片（貼上或選檔加入），送出後清空
    待送圖片: Vec<圖片附件>,
    /// 附圖相關的提示文字（格式不支援、超過大小…）
    附件訊息: String,
    /// 全域配色
    外觀: 外觀設定,
    顯示外觀窗: bool,
    /// 單則訊息的額外樣式，key 是聊天記錄的索引
    訊息樣式: std::collections::BTreeMap<usize, 訊息樣式>,
    /// 使用者剛選取了哪一則訊息（用來決定浮動樣式列要作用在誰身上）
    選取訊息: Option<usize>,
    /// 浮動樣式列的顯示位置
    樣式列位置: Option<egui::Pos2>,
    聊天記錄: Vec<String>,
    狀態列: String,
    忙碌: bool,
    /// 注音／中文輸入法是否正在組字（Preedit 中）。
    /// 如此組字時`Enter`方為「選字」，而非「送出」。
    注音組字中: bool,
    /// logic() 算出的送出意圖，暫存給ui()方法使用，且0.37版本將update拆成兩階段
    待送出: bool,

    選定後端: 後端種類,
    選定供應商: String,
    選定工具: 工具策略,
    模型輸入: String,

    系統提示詞: String,
    顯示系統提示詞: bool,

    搜索詞: String,
    顯示搜索窗: bool,

    顯示監控窗: bool,
    監控頁: u8,

    顯示目錄窗: bool,
    瀏覽路徑: String,
    路徑輸入: String,
    子目錄: Vec<String>,
    已列路徑: String,
    目錄訊息: String,

    用wsl: bool,
    用podman: bool,

    顯示談資窗: bool,
    談資草稿: String,
    會話清單: Vec<String>,
    目前會話: usize,
    新會話名: String,
    顯示會話窗: bool,

    指令送: Sender<指令>,
    回報收: Receiver<回報>,
}

impl GuiApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let 字型 = 載入中文字型(&cc.egui_ctx);
        // 開場就把上次存下來的主題套上，不然第一幀會閃一下預設深色
        let 外觀 = 外觀設定::讀取();
        cc.egui_ctx.set_visuals(外觀.轉視覺());

        let (指令送, 指令收) = mpsc::channel();
        let (回報送, 回報收) = mpsc::channel();
        啟動背景工作(指令收, 回報送, cc.egui_ctx.clone());
        let (用wsl, 用podman) = adapter::環境狀態();
        let 環境摘要 = format!(
            "[系統] 執行環境：{} + {}",
            if 用wsl { "WSL" } else { "Windows" },
            if 用podman { "Podman 沙箱" } else { "本機（無沙箱）" }
        );

        Self {
            輸入框: String::new(),
            待送圖片: Vec::new(),
            附件訊息: String::new(),
            外觀,
            顯示外觀窗: false,
            訊息樣式: std::collections::BTreeMap::new(),
            選取訊息: None,
            樣式列位置: None,
            聊天記錄: vec![format!("[系統] 中文字型：{}\n", 字型), 環境摘要],
            狀態列: "正在初始化…".into(),
            忙碌: false,
            注音組字中: false,
            待送出: false,
            選定後端: 讀取後端種類(),
            選定供應商: adapter::設定值("", "generic_provider", "GENERIC_PROVIDER", ""),
            選定工具: 工具策略::自動,
            模型輸入: String::new(),
            系統提示詞: String::new(),
            顯示系統提示詞: false,
            搜索詞: String::new(),
            顯示搜索窗: false,
            顯示監控窗: false,
            監控頁: 0,
            顯示目錄窗: false,
            瀏覽路徑: adapter::工作目錄顯示(),
            路徑輸入: String::new(),
            子目錄: Vec::new(),
            已列路徑: String::new(),
            目錄訊息: String::new(),
            用wsl: adapter::環境狀態().0,
            用podman: adapter::環境狀態().1,
            顯示談資窗: false,
            談資草稿: String::new(),
            會話清單: vec!["預設會話".to_string()],
            目前會話: 0,
            新會話名: String::new(),
            顯示會話窗: false,
            指令送,
            回報收,
        }
    }

    fn 送出(&mut self) {
        let 文字 = self.輸入框.trim().to_string();
        // 只有圖片、沒有文字也要能送（例如「這張圖哪裡錯？」直接貼圖）
        if (文字.is_empty() && self.待送圖片.is_empty()) || self.忙碌 {
            return;
        }
        let 圖片: Vec<String> = self.待送圖片.iter().map(|圖| 圖.資料網址.clone()).collect();
        self.輸入框.clear();
        self.待送圖片.clear();
        self.附件訊息.clear();
        if 圖片.is_empty() {
            self.聊天記錄.push(format!("爾曰：{}", 文字));
        } else {
            self.聊天記錄
                .push(format!("你：{}（附圖 {} 張）", 文字, 圖片.len()));
        }
        self.忙碌 = true;
        let _ = self.指令送.send(指令::對話(文字, 圖片));
    }

    /// 把一張圖片加進待送清單，順便更新提示文字
    fn 加入圖片(&mut self, 結果: Result<圖片附件, String>) {
        match 結果 {
            Ok(圖) => {
                self.附件訊息 = format!("已附加：{}", 圖.名稱);
                self.待送圖片.push(圖);
            }
            Err(訊息) => self.附件訊息 = 訊息,
        }
    }

    /// 從檔案路徑讀一張圖（拖放、選檔共用）
    fn 加入圖片檔(&mut self, 路徑: &std::path::Path, ctx: &egui::Context) {
        let 名稱 = 路徑
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "圖片".into());
        match std::fs::read(路徑) {
            Ok(位元) => self.加入圖片(圖片附件::由位元組(&名稱, &位元, ctx)),
            Err(e) => self.附件訊息 = format!("讀取 {} 失敗：{}", 名稱, e),
        }
    }

    /// 系統原生選檔對話框（rfd）。比自製瀏覽器快，而且能直接用系統的「最近使用」。
    fn 選擇圖片檔(&mut self, ctx: &egui::Context) {
        let 目前 = adapter::工作目錄顯示();
        let mut 對話 = rfd::FileDialog::new()
            .set_title("選擇要給模型的圖片")
            .add_filter("圖片", &["png", "jpg", "jpeg", "gif", "webp"]);
        if std::path::Path::new(&目前).is_dir() {
            對話 = 對話.set_directory(&目前);
        }
        if let Some(路徑組) = 對話.pick_files() {
            for 路徑 in 路徑組 {
                self.加入圖片檔(&路徑, ctx);
            }
        }
    }

    /// 系統原生資料夾選取。原本的自製瀏覽器保留（無需額外依賴），
    /// 這裡多一條「一次跳到目標資料夾」的路。
    fn 選擇工作目錄(&mut self) {
        let 目前 = adapter::工作目錄顯示();
        let mut 對話 = rfd::FileDialog::new().set_title("選擇工作目錄");
        if std::path::Path::new(&目前).is_dir() {
            對話 = 對話.set_directory(&目前);
        }
        if let Some(目錄) = 對話.pick_folder() {
            adapter::設證據路徑(&目錄.to_string_lossy());
            let 顯示 = adapter::工作目錄顯示();
            self.目錄訊息 = format!("已切換：{}", 顯示);
            self.瀏覽路徑 = 顯示;
            self.已列路徑.clear();
        }
    }

    fn 收取回報(&mut self) {
        // try_recv 不阻塞：沒訊息就立刻回來畫下一幀
        while let Ok(回報) = self.回報收.try_recv() {
            match 回報 {
                回報::一行(文字) => self.聊天記錄.push(文字),
                回報::狀態(文字) => self.狀態列 = 文字,
                回報::勞形(值) => self.忙碌 = 值,
                回報::會話清單(清單, 目前) => {
                    self.會話清單 = 清單;
                    self.目前會話 = 目前;
                }
            }
        }
    }

    /// 在「任何」TextEdit 處理事件之前呼叫（頂部的模型輸入框也是 TextEdit，會抹除事件）。
    /// 一次讀取同時完成兩件事：
    ///   1. 追蹤注音是否正在組字（Preedit 中的 Enter 是選字，不是送出）
    ///   2. 判斷這一幀是否按了「全新的」Enter（排除按住不放的 key-repeat）
    /// 回傳：是否為有效的`送出Enter`(還需搭配輸入框有無焦點)
    fn 讀取輸入事件(&mut self, ctx: &egui::Context) -> bool {
        ctx.input(|i| {
            let mut 按下全新按鍵 = false;
            let mut 本幀剛選字 = false;
            for 事件 in &i.events {
                match 事件 {
                    //此時的 Enter 是「選字」
                    egui::Event::Ime(egui::ImeEvent::Preedit { .. }) => {
                        self.注音組字中 = true;
                    }
                    // 選字完成：清除組字狀態，但要記住「本幀剛選字」
                    // Windows 注音有時會把 Commit 與 Key::Enter 放在同一幀，
                    // 那個 Enter 是選字副作用，不能當成送出。
                    egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                        self.注音組字中 = false;
                        本幀剛選字 = true;
                    }
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        pressed: true,
                        repeat: false,
                        ..
                    } => 按下全新按鍵 = true,
                    _ => {}
                }
            }
            按下全新按鍵 && !本幀剛選字
        })
    }
}

impl eframe::App for GuiApp {
    /// update為兩階段：
    /// logic只處理資料（收 channel、讀輸入事件）。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.收取回報();
        // 必須在任何 TextEdit 之前讀，否則 Event::Ime / Key 會被吃掉。
        // logic() 在 ui() 之前執行，正好滿足這個時機需求。
        let 送出鍵 = self.讀取輸入事件(ctx);
        // 把結果暫存，讓 ui() 使用（logic 與 ui 是不同方法，無法共用區域變數）
        self.待送出 = 送出鍵 && !self.注音組字中 && !self.忙碌;

        // Ctrl+V：剪貼簿裡有圖片就當附件；沒有就放行，讓 egui 照常貼上文字
        let 按下貼上 = ctx.input(|i| {
            i.modifiers.command && !i.modifiers.shift && i.key_pressed(egui::Key::V)
        });
        if 按下貼上 && !self.忙碌 {
            if let Some(圖) = 剪貼簿圖片(ctx) {
                self.加入圖片(Ok(圖));
            }
        }

        // 拖放：資料夾 → 切工作目錄；圖片 → 附件
        for 檔 in ctx.input(|i| i.raw.dropped_files.clone()) {
            let 路徑 = 檔.path().to_path_buf();
            if 路徑.as_os_str().is_empty() {
                continue;
            }
            if 路徑.is_dir() {
                adapter::設證據路徑(&路徑.to_string_lossy());
                let 顯示 = adapter::工作目錄顯示();
                self.目錄訊息 = format!("已切換：{}", 顯示);
                self.瀏覽路徑 = 顯示;
                self.已列路徑.clear();
            } else {
                self.加入圖片檔(&路徑, ctx);
            }
        }
    }

    /// 第二階段：只負責繪製。傳入的 Ui 沒有 margin，需自行包 Panel。
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let 可以送出 = self.待送出;

        egui::Panel::top("設定列").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("後端");
                let 原本 = self.選定後端;
                let 原本供應商 = self.選定供應商.clone();
                let mut 切換 = false;
                egui::ComboBox::from_id_salt("後端選單")
                    .selected_text(match self.選定後端 {
                        後端種類::DeepSeek => "deepseek".to_string(),
                        後端種類::Coarena => "coarena".to_string(),
                        後端種類::通用 => {
                            if self.選定供應商.is_empty() {
                                "通用（未指定）".to_string()
                            } else {
                                format!("通用：{}", self.選定供應商)
                            }
                        }
                    })
                    .width(130.0)
                    .show_ui(ui, |ui| {
                        // 這兩個是為本專案調過的專屬後端，直接可用、不必自己填端點
                        ui.label(egui::RichText::new("推薦").small().strong());
                        for (種類, 文字) in [
                            (後端種類::DeepSeek, "deepseek"),
                            (後端種類::Coarena, "coarena"),
                        ] {
                            if ui.selectable_value(&mut self.選定後端, 種類, 文字).clicked() {
                                切換 = true;
                            }
                        }
                        ui.separator();
                        ui.label(egui::RichText::new("通用（providers）").italics().weak());
                        let 供應商 = adapter::通用供應商選項();
                        if 供應商.is_empty() {
                            ui.label(egui::RichText::new("（config.json 尚無 providers）").small().weak());
                        } else {
                            // 通用後端的所有項目共用同一個 enum 變體，若用 selectable_value
                            // 會全部亮起；改以「供應商鍵」判斷選取狀態。
                            for (鍵, 顯示名) in &供應商 {
                                let 已選 = self.選定後端 == 後端種類::通用
                                    && self.選定供應商 == *鍵;
                                let 標籤 = if 顯示名 == 鍵 {
                                    鍵.clone()
                                } else {
                                    format!("{}（{}）", 顯示名, 鍵)
                                };
                                if ui.selectable_label(已選, 標籤).clicked() {
                                    self.選定後端 = 後端種類::通用;
                                    self.選定供應商 = 鍵.clone();
                                    切換 = true;
                                }
                            }
                        }
                    });
                let 真的切換 = 切換
                    && (self.選定後端 != 原本 || self.選定供應商 != 原本供應商);
                if 真的切換 && !self.忙碌 {
                    adapter::設值("", "generic_provider", &self.選定供應商);
                    let _ = self.指令送.send(指令::切換後端(self.選定後端));
                }

                ui.separator();
                ui.label("模型");
                ui.add_enabled(
                    !self.忙碌,
                    egui::TextEdit::singleline(&mut self.模型輸入)
                        .hint_text("輸入模型名稱")
                        .desired_width(180.0),
                );
                if ui
                    .add_enabled(
                        !self.忙碌 && !self.模型輸入.trim().is_empty(),
                        egui::Button::new("套用"),
                    )
                    .clicked()
                {
                    let _ = self
                        .指令送
                        .send(指令::改模型(self.模型輸入.trim().to_string()));
                }

                ui.separator();
                ui.label("工具");
                let 原工具 = self.選定工具;
                egui::ComboBox::from_id_salt("工具選單")
                    .selected_text(工具名稱(self.選定工具))
                    .width(70.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.選定工具, 工具策略::自動, "auto");
                        ui.selectable_value(&mut self.選定工具, 工具策略::開啟, "on");
                        ui.selectable_value(&mut self.選定工具, 工具策略::關閉, "off");
                    });
                if self.選定工具 != 原工具 && !self.忙碌 {
                    let _ = self.指令送.send(指令::設工具(self.選定工具));
                }

                ui.separator();
                ui.label("系統");
                let 原wsl = self.用wsl;
                egui::ComboBox::from_id_salt("系統選單")
                    .selected_text(if self.用wsl { "WSL" } else { "Windows" })
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.用wsl, false, "Windows");
                        ui.selectable_value(&mut self.用wsl, true, "WSL");
                    });
                if self.用wsl != 原wsl {
                    adapter::設環境(self.用wsl, self.用podman);
                }

                ui.label("沙箱");
                let 原podman = self.用podman;
                egui::ComboBox::from_id_salt("沙箱選單")
                    .selected_text(if self.用podman { "Podman" } else { "無" })
                    .width(65.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.用podman, true, "Podman");
                        ui.selectable_value(&mut self.用podman, false, "無（本機）");
                    });
                if self.用podman != 原podman {
                    adapter::設環境(self.用wsl, self.用podman);
                }

                ui.separator();
                let 目前目錄 = adapter::工作目錄顯示();
                let 顯示 = if 目前目錄.chars().count() > 28 {
                    format!("…{}", 目前目錄.chars().rev().take(26).collect::<String>().chars().rev().collect::<String>())
                } else {
                    目前目錄.clone()
                };
                if ui
                    .button(format!("工作目錄：{}", 顯示))
                    .on_hover_text(format!("容器內 /app 對應本機 {}\n點擊可切換磁碟與任意子目錄", 目前目錄))
                    .clicked()
                {
                    self.瀏覽路徑 = 目前目錄;
                    self.路徑輸入 = self.瀏覽路徑.clone();
                    self.已列路徑.clear();
                    self.目錄訊息.clear();
                    self.顯示目錄窗 = true;
                }

                ui.separator();
                if ui.button("網頁搜索").clicked() {
                    self.顯示搜索窗 = !self.顯示搜索窗;
                }
                if ui.button("談資").clicked() {
                    self.顯示談資窗 = !self.顯示談資窗;
                }
                if ui.button("此起彼伏").clicked() {
                    self.顯示會話窗 = !self.顯示會話窗;
                }
                if ui.button("系統提示詞").clicked() {
                    self.顯示系統提示詞 = !self.顯示系統提示詞;
                }
                if ui
                    .button("外觀")
                    .on_hover_text("背景／文字／強調色與陰影")
                    .clicked()
                {
                    self.顯示外觀窗 = !self.顯示外觀窗;
                }
                if ui.add_enabled(!self.忙碌, egui::Button::new("清空對話")).clicked() {
                    self.聊天記錄.clear();
                    self.訊息樣式.clear();
                    self.選取訊息 = None;
                    let _ = self.指令送.send(指令::清空);
                }

                // 三個監控按鈕推到工具列右上方
                let 間距 = (ui.available_width() - 230.0).max(0.0);
                ui.add_space(間距);
                if ui.button("記憶體").clicked() {
                    self.監控頁 = 0;
                    self.顯示監控窗 = true;
                }
                if ui.button("攔截次數").clicked() {
                    self.監控頁 = 1;
                    self.顯示監控窗 = true;
                }
                if ui.button("容器狀態").clicked() {
                    self.監控頁 = 2;
                    self.顯示監控窗 = true;
                }
            });
            ui.label(egui::RichText::new(&self.狀態列).small().weak());
        });

        egui::Window::new("系統提示詞")
            .open(&mut self.顯示系統提示詞)
            .default_size([520.0, 320.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("每則發送訊息給模型的指示。修改後按「套用」生效。");
                ui.add_space(4.0);
                ui.add_sized(
                    [480.0, 180.0],
                    egui::TextEdit::multiline(&mut self.系統提示詞)
                        .hint_text("例如：你是一位嚴謹的 Rust 工程師，回答請精簡並附程式碼。"),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("套用").clicked() {
                        let _ = self
                            .指令送
                            .send(指令::設系統提示詞(self.系統提示詞.clone()));
                    }
                    if ui.button("清空").clicked() {
                        self.系統提示詞.clear();
                        let _ = self.指令送.send(指令::設系統提示詞(String::new()));
                    }
                    ui.label(
                        egui::RichText::new(format!("{} 字", self.系統提示詞.chars().count()))
                            .small()
                            .weak(),
                    );
                });
            });

        egui::Window::new("談資（跨輪次對話摘要）")
            .open(&mut self.顯示談資窗)
            .default_size([540.0, 340.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("談資會以 <shared_memory> 標籤包覆，附在系統提示詞後方送給模型。");
                ui.add_space(4.0);
                let 回應 = ui.add_sized(
                    [510.0, 180.0],
                    egui::TextEdit::multiline(&mut self.談資草稿)
                        .hint_text("在此撰寫本輪次的對話摘要／背景脈絡…"),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(!self.忙碌, egui::Button::new("加以陟智（追加）")).clicked() {
                        let _ = self.指令送.send(指令::追加談資(self.談資草稿.clone()));
                    }
                    if ui.add_enabled(!self.忙碌, egui::Button::new("筆走龍蛇（重寫）")).clicked() {
                        let _ = self.指令送.send(指令::重寫談資(self.談資草稿.clone()));
                    }
                    ui.label(egui::RichText::new(format!("{} 字", self.談資草稿.chars().count())).small().weak());
                });
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new("加以陟智＝保留既有談資並追加；筆走龍蛇＝以本框內容整段取代")
                        .small()
                        .weak(),
                );
                let _ = 回應;
            });

        egui::Window::new("此起彼伏（會話切換）")
            .open(&mut self.顯示會話窗)
            .default_size([520.0, 320.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("點擊會話名稱即可切換；每個會話擁有各自的上下文與談資。");
                ui.add_space(4.0);
                let mut 待切換: Option<usize> = None;
                let mut 待刪除: Option<usize> = None;
                egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                    for (索引, 名稱) in self.會話清單.iter().enumerate() {
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let 選中 = 索引 == self.目前會話;
                                let 標籤 = if 選中 { format!("● {}", 名稱) } else { format!("○ {}", 名稱) };
                                if ui.selectable_label(選中, 標籤).clicked() {
                                    待切換 = Some(索引);
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.add_enabled(self.會話清單.len() > 1, egui::Button::new("刪除")).clicked() {
                                        待刪除 = Some(索引);
                                    }
                                });
                            });
                        });
                    }
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add_sized([300.0, 22.0], egui::TextEdit::singleline(&mut self.新會話名).hint_text("新會話名稱"));
                    if ui.add_enabled(!self.忙碌, egui::Button::new("新增會話")).clicked() {
                        let _ = self.指令送.send(指令::新會話(self.新會話名.clone()));
                        self.新會話名.clear();
                    }
                });
                if let Some(索引) = 待切換 {
                    if 索引 != self.目前會話 {
                        self.目前會話 = 索引;
                        self.聊天記錄.clear();
                        let _ = self.指令送.send(指令::切換會話(索引));
                    }
                }
                if let Some(索引) = 待刪除 {
                    self.會話清單.remove(索引);
                    if self.目前會話 >= self.會話清單.len() && !self.會話清單.is_empty() {
                        self.目前會話 = self.會話清單.len() - 1;
                    }
                    let _ = self.指令送.send(指令::刪除會話(索引));
                }
            });

        egui::Window::new("網頁搜索（直接搜尋，不經模型）")
            .open(&mut self.顯示搜索窗)
            .default_size([520.0, 180.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.label("直接上網搜尋，結果會顯示在聊天記錄，不會送給模型。");
                ui.add_space(6.0);
                ui.add_sized(
                    [480.0, 60.0],
                    egui::TextEdit::multiline(&mut self.搜索詞)
                        .hint_text("輸入搜尋關鍵字"),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui: &mut egui::Ui| {
                    if ui.add_enabled(!self.忙碌, egui::Button::new("搜索")).clicked()
                        && !self.搜索詞.trim().is_empty()
                    {
                        let _ = self.指令送.send(指令::直接搜索(
                            self.搜索詞.trim().to_string(),
                            5,
                        ));
                    }
                    ui.label(egui::RichText::new("每次搜索資料固定為五筆").small().weak());
                });
            });

        egui::Window::new("系統監控")
            .open(&mut self.顯示監控窗)
            .default_size([460.0, 240.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.horizontal(|ui| {
                    if ui.selectable_label(self.監控頁 == 0, "行程記憶體").clicked() { self.監控頁 = 0; }
                    if ui.selectable_label(self.監控頁 == 1, "攔截次數").clicked() { self.監控頁 = 1; }
                    if ui.selectable_label(self.監控頁 == 2, "容器狀態").clicked() { self.監控頁 = 2; }
                });
                ui.separator();
                let 狀態 = adapter::執行狀態快照();
                match self.監控頁 {
                    0 => {
                        ui.label("目前行程（圖形介面 GUI）常駐記憶體占用：");
                        ui.heading(目前記憶體MB());
                        ui.separator();
                        ui.label("核心層（CLI 模式）獨立量測：");
                        ui.label("Working Set 約 12 MB ／ Private Bytes 約 3.2 MB");
                        ui.label(egui::RichText::new("GUI 數值較高係因載入 egui 渲染、字型與視窗系統；兩者皆不含模型推論。").small().weak());
                    }
                    1 => {
                        let 次數 = 狀態["攔截危險指令次數"].as_u64().unwrap_or(0);
                        ui.label("累計攔截危險指令次數：");
                        ui.heading(format!("{} 次", 次數));
                        ui.label(egui::RichText::new("包含路徑穿越、敏感檔案與高風險指令攔截。").small().weak());
                    }
                    _ => {
                        ui.label(format!("目前環境：{} + {}",
                            狀態["作業系統"].as_str().unwrap_or("?"),
                            狀態["沙箱"].as_str().unwrap_or("?")));
                        ui.label(format!("工作目錄（容器內 /app）：{}", adapter::工作目錄顯示()));
                        ui.separator();
                        ui.label("容器生命週期統計：");
                        ui.label(format!("執行次數：{}", 狀態["容器執行次數"].as_u64().unwrap_or(0)));
                        ui.label(format!("成功：{}　失敗：{}　熔斷：{}",
                            狀態["容器成功次數"].as_u64().unwrap_or(0),
                            狀態["容器失敗次數"].as_u64().unwrap_or(0),
                            狀態["容器熔斷次數"].as_u64().unwrap_or(0)));
                        ui.separator();
                        ui.label("最近狀態：");
                        ui.heading(狀態["最近容器狀態"].as_str().unwrap_or("未知"));
                    }
                }
            });

        // 原生對話框不能在視窗閉包裡開（.open() 已借用 self），先記旗標，關窗後再執行
        let mut 請求原生選取 = false;
        egui::Window::new("工作目錄（容器內 /app 的來源）")
            .open(&mut self.顯示目錄窗)
            .default_size([540.0, 420.0])
            .resizable(true)
            .show(ui.ctx(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("磁碟");
                    for 碟 in 可用磁碟() {
                        let 根 = if 碟.ends_with('/') { 碟.clone() } else { format!("{}/", 碟) };
                        let 在此碟 = self.瀏覽路徑 == 根 || self.瀏覽路徑.starts_with(&根);
                        if ui.selectable_label(在此碟, 碟.clone()).clicked() {
                            self.瀏覽路徑 = 根;
                        }
                    }
                });

                ui.horizontal(|ui| {
                    if ui.button("上層").clicked() {
                        self.瀏覽路徑 = 上層目錄(&self.瀏覽路徑);
                    }
                    if ui.button("重整").clicked() {
                        self.已列路徑.clear();
                    }
                    ui.label(egui::RichText::new(&self.瀏覽路徑).strong());
                });

                ui.horizontal(|ui| {
                    ui.label("路徑");
                    let 編輯 = ui.add(
                        egui::TextEdit::singleline(&mut self.路徑輸入)
                            .desired_width(330.0)
                            .hint_text("例：D:/專案/資料"),
                    );
                    let 前往 = ui.button("探囊").clicked()
                        || (編輯.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                    if 前往 {
                        let 正規 = 正規目錄(&self.路徑輸入);
                        if std::path::Path::new(&正規).is_dir() {
                            self.瀏覽路徑 = 正規;
                            self.目錄訊息.clear();
                        } else {
                            self.目錄訊息 = format!("目錄不存在：{}", 正規);
                        }
                    }
                });

                ui.separator();
                if self.已列路徑 != self.瀏覽路徑 {
                    self.子目錄 = 列出子目錄(&self.瀏覽路徑);
                    self.已列路徑 = self.瀏覽路徑.clone();
                    self.路徑輸入 = self.瀏覽路徑.clone();
                }
                egui::ScrollArea::vertical()
                    .max_height(210.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.子目錄.is_empty() {
                            ui.label(egui::RichText::new("（無子目錄或無法讀取）").weak());
                        } else {
                            for 名 in &self.子目錄 {
                                if ui.selectable_label(false, format!("▸ {}", 名)).clicked() {
                                    self.瀏覽路徑 = if self.瀏覽路徑.ends_with('/') {
                                        format!("{}{}", self.瀏覽路徑, 名)
                                    } else {
                                        format!("{}/{}", self.瀏覽路徑, 名)
                                    };
                                }
                            }
                        }
                    });

                ui.separator();
                ui.label(format!("容器內 /app  等同  本機 {}", self.瀏覽路徑));
                ui.horizontal(|ui| {
                    if ui.button("選定此目錄").clicked() {
                        if std::path::Path::new(&self.瀏覽路徑).is_dir() {
                            adapter::設證據路徑(&self.瀏覽路徑);
                            self.目錄訊息 = "已套用，後續工具呼叫立即生效".to_string();
                            self.聊天記錄.push(format!(
                                "[系統] 工作目錄已切換為 {}（容器內 /app）",
                                self.瀏覽路徑
                            ));
                        } else {
                            self.目錄訊息 = "目錄不存在，無法套用".to_string();
                        }
                    }
                    // 系統原生對話框：一次跳到目標資料夾，不用一層層點
                    if ui
                        .button("瀏覽…")
                        .on_hover_text("用系統的資料夾選取視窗")
                        .clicked()
                    {
                        請求原生選取 = true;
                    }
                    if !self.目錄訊息.is_empty() {
                        ui.label(egui::RichText::new(&self.目錄訊息).small().weak());
                    }
                });
            });
        if 請求原生選取 {
            self.選擇工作目錄();
        }

        egui::Panel::bottom("輸入列").show(ui, |ui| {
            // 送出鍵與注音狀態已在 logic() 讀取（那時事件還沒被 TextEdit 吃掉）
            // ---- 待送圖片：縮圖預覽，可逐張移除 ----
            if !self.待送圖片.is_empty() {
                let mut 移除 = None;
                ui.horizontal_wrapped(|ui| {
                    for (序, 圖) in self.待送圖片.iter().enumerate() {
                        ui.allocate_ui(egui::vec2(72.0, 78.0), |ui| {
                            ui.vertical(|ui| {
                                match &圖.縮圖 {
                                    Some(貼圖) => {
                                        ui.add(
                                            egui::Image::new(
                                                egui::load::SizedTexture::from_handle(貼圖),
                                            )
                                            .fit_to_exact_size(egui::vec2(64.0, 64.0)),
                                        );
                                    }
                                    None => {
                                        ui.label("（無預覽）");
                                    }
                                }
                                let 短名: String = 圖.名稱.chars().take(8).collect();
                                if ui
                                    .small_button(format!("✕ {}", 短名))
                                    .on_hover_text(&圖.名稱)
                                    .clicked()
                                {
                                    移除 = Some(序);
                                }
                            });
                        });
                    }
                });
                if let Some(序) = 移除 {
                    self.待送圖片.remove(序);
                    self.附件訊息.clear();
                }
            }
            if !self.附件訊息.is_empty() {
                ui.label(egui::RichText::new(&self.附件訊息).small().weak());
            }

            // ---- 輸入框與按鈕：預留按鈕寬度，避免 multiline 把按鈕擠出視窗 ----
            let 按鈕寬 = 76.0;
            let 圖片鈕寬 = 52.0;
            let 間距 = ui.spacing().item_spacing.x;
            let 輸入框寬 = (ui.available_width() - 按鈕寬 - 圖片鈕寬 - 間距 * 2.0).max(80.0);

            ui.horizontal(|ui| {
                // 貼上幾十行提示詞時，multiline 會一直長高，把整個輸入列撐到看不見
                // （面板高度等於內容高度）。外面套一層限高的捲動區即可。
                let mut 有焦點 = false;
                egui::ScrollArea::vertical()
                    .id_salt("輸入框捲動區")
                    .max_height(160.0)
                    .max_width(輸入框寬)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_min_width(輸入框寬);
                        let 輸入框 = ui.add_enabled(
                            !self.忙碌,
                            egui::TextEdit::multiline(&mut self.輸入框)
                                .hint_text("輸入訊息（Enter 送出 · Shift+Enter 換行 · Ctrl+V 貼圖）")
                                .desired_rows(2)
                                .desired_width(輸入框寬)
                                // Enter 不再插入換行，改由我們判斷送出；换行改用 Shift+Enter
                                .return_key(egui::KeyboardShortcut::new(
                                    egui::Modifiers::SHIFT,
                                    egui::Key::Enter,
                                )),
                        );
                        有焦點 = 輸入框.has_focus();
                    });
                // Enter 送出（限非組字、非忙碌，且輸入框有焦點）
                if 可以送出 && 有焦點 {
                    self.送出();
                }

                // 按鈕固定在右側，給它明確的寬度與高度；忙碌時整組禁用（自動灰掉）
                let 還沒送出 = !self.忙碌;
                ui.add_enabled_ui(還沒送出, |ui| {
                    if ui
                        .add_sized([圖片鈕寬, 38.0], egui::Button::new("圖片"))
                        .on_hover_text("選擇圖片檔（也可 Ctrl+V 貼上或直接拖放檔案）")
                        .clicked()
                    {
                        self.選擇圖片檔(ui.ctx());
                    }
                    if ui
                        .add_sized([按鈕寬, 38.0], egui::Button::new("送出"))
                        .clicked()
                    {
                        self.送出();
                    }
                });
            });

            if self.忙碌 {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("模型處理中…（介面仍可操作）");
                });
            }
        });

        // ---- 外觀：全域配色 ----
        if self.顯示外觀窗 {
            let mut 套用 = false;
            let mut 存檔 = false;
            egui::Window::new("外觀")
                .default_size([300.0, 260.0])
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.label(egui::RichText::new("預設主題").strong());
                    ui.horizontal_wrapped(|ui| {
                        for (名, 設定) in [
                            ("深夜", 外觀設定::default()),
                            (
                                "終端",
                                外觀設定 {
                                    背景: egui::Color32::from_rgb(0x00, 0x0a, 0x06),
                                    面板: egui::Color32::from_rgb(0x05, 0x14, 0x0d),
                                    文字: egui::Color32::from_rgb(0x4a, 0xf0, 0x9a),
                                    強調: egui::Color32::from_rgb(0x00, 0xff, 0x9c),
                                    陰影: true,
                                },
                            ),
                            (
                                "紙張",
                                外觀設定 {
                                    背景: egui::Color32::from_rgb(0xf6, 0xf2, 0xe8),
                                    面板: egui::Color32::from_rgb(0xff, 0xfd, 0xf7),
                                    文字: egui::Color32::from_rgb(0x2b, 0x26, 0x1e),
                                    強調: egui::Color32::from_rgb(0xb4, 0x62, 0x2a),
                                    陰影: true,
                                },
                            ),
                            (
                                "藍灰",
                                外觀設定 {
                                    背景: egui::Color32::from_rgb(0x1d, 0x24, 0x2f),
                                    面板: egui::Color32::from_rgb(0x26, 0x30, 0x3d),
                                    文字: egui::Color32::from_rgb(0xdf, 0xe7, 0xf2),
                                    強調: egui::Color32::from_rgb(0x5a, 0xa9, 0xff),
                                    陰影: true,
                                },
                            ),
                        ] {
                            if ui.button(名).clicked() {
                                self.外觀 = 設定;
                                套用 = true;
                                存檔 = true;
                            }
                        }
                    });
                    ui.separator();
                    ui.label(egui::RichText::new("自訂").strong());
                    let mut 改了 = false;
                    改了 |= ui
                        .horizontal(|ui| {
                            ui.label("背景");
                            套用 |= ui.color_edit_button_srgba(&mut self.外觀.背景).changed();
                            ui.label("面板");
                            套用 |= ui.color_edit_button_srgba(&mut self.外觀.面板).changed();
                            false
                        })
                        .inner;
                    改了 |= ui
                        .horizontal(|ui| {
                            ui.label("文字");
                            套用 |= ui.color_edit_button_srgba(&mut self.外觀.文字).changed();
                            ui.label("強調");
                            套用 |= ui.color_edit_button_srgba(&mut self.外觀.強調).changed();
                            false
                        })
                        .inner;
                    let _ = 改了;
                    套用 |= ui.checkbox(&mut self.外觀.陰影, "視窗與彈窗陰影").changed();
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui.button("套用並記住").clicked() {
                            self.外觀.存檔();
                            self.聊天記錄.push("[系統] 外觀已儲存到 config.json".to_string());
                        }
                        if ui.button("恢復預設").clicked() {
                            self.外觀 = 外觀設定::default();
                            套用 = true;
                            存檔 = true;
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "提示：在聊天區拖曳選取文字，放開後會出現上色工具列。",
                        )
                        .small()
                        .weak(),
                    );
                });
            if 存檔 {
                self.外觀.存檔();
            }
            if 套用 {
                ui.ctx().set_visuals(self.外觀.轉視覺());
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .auto_shrink([false; 2])
                .show(ui, |ui| {
                    // 迴圈內不能直接改 self（借用了聊天記錄），先收集再套用
                    let mut 新選取: Option<(usize, egui::Pos2)> = None;
                    let mut 待套樣式: Option<(usize, 訊息樣式)> = None;
                    for (序, 行) in self.聊天記錄.iter().enumerate() {
                        let 樣式 = self.訊息樣式.get(&序).copied().unwrap_or_default();
                        let mut 文字 = egui::RichText::new(行);
                        if let Some(色) = 樣式.顏色 {
                            文字 = 文字.color(色);
                        }
                        let 標籤 = egui::Label::new(文字).selectable(true);
                        let 回應 = if 樣式.陰影 {
                            egui::Frame::new()
                                .fill(混色(self.外觀.背景, self.外觀.文字, 0.08))
                                .inner_margin(egui::Margin::symmetric(8, 5))
                                .corner_radius(6)
                                .show(ui, |ui| ui.add(標籤))
                                .inner
                        } else {
                            ui.add(標籤)
                        };
                        // 拖曳選取後放開 → 記住是哪一則、在哪裡彈出工具列
                        if 回應.drag_stopped() {
                            if let Some(位) = ui.ctx().input(|i| i.pointer.interact_pos()) {
                                新選取 = Some((序, 位));
                            }
                        }
                        // 右鍵也能叫出同一組選項（不想拖曳時的替代路徑）
                        回應.context_menu(|ui| {
                            ui.label(egui::RichText::new("文字顏色").small().weak());
                            ui.horizontal(|ui| {
                                for (名, 色) in 色票 {
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new("●").color(色).size(16.0),
                                            )
                                            .frame(false),
                                        )
                                        .on_hover_text(名)
                                        .clicked()
                                    {
                                        待套樣式 = Some((
                                            序,
                                            訊息樣式 {
                                                顏色: Some(色),
                                                ..樣式
                                            },
                                        ));
                                        ui.close();
                                    }
                                }
                            });
                            let mut 影 = 樣式.陰影;
                            if ui.checkbox(&mut 影, "加上陰影底色").changed() {
                                待套樣式 = Some((
                                    序,
                                    訊息樣式 {
                                        陰影: 影,
                                        ..樣式
                                    },
                                ));
                            }
                            if ui.button("恢復原樣").clicked() {
                                待套樣式 = Some((序, 訊息樣式::default()));
                                ui.close();
                            }
                        });
                        ui.add_space(3.0);
                    }
                    if let Some((序, 位)) = 新選取 {
                        self.選取訊息 = Some(序);
                        self.樣式列位置 = Some(位);
                    }
                    if let Some((序, 樣式)) = 待套樣式 {
                        if 樣式.顏色.is_none() && !樣式.陰影 {
                            self.訊息樣式.remove(&序);
                        } else {
                            self.訊息樣式.insert(序, 樣式);
                        }
                    }
                });
        });

        // ---- 選取後的浮動樣式列 ----
        if let (Some(序), Some(位)) = (self.選取訊息, self.樣式列位置) {
            let 目前 = self.訊息樣式.get(&序).copied().unwrap_or_default();
            let mut 關閉 = false;
            let mut 套用: Option<訊息樣式> = None;
            egui::Area::new(egui::Id::unique("樣式浮動列"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(
                    位.x.clamp(8.0, ui.ctx().content_rect().width() - 260.0),
                    (位.y - 46.0).max(8.0),
                ))
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("顏色").small().weak());
                            for (名, 色) in 色票 {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("●").color(色).size(16.0),
                                        )
                                        .frame(false),
                                    )
                                    .on_hover_text(名)
                                    .clicked()
                                {
                                    套用 = Some(訊息樣式 {
                                        顏色: Some(色),
                                        ..目前
                                    });
                                }
                            }
                            ui.separator();
                            let mut 影 = 目前.陰影;
                            if ui.checkbox(&mut 影, "陰影").changed() {
                                套用 = Some(訊息樣式 { 陰影: 影, ..目前 });
                            }
                            if ui.button("重設").clicked() {
                                套用 = Some(訊息樣式::default());
                            }
                            if ui.button("滾木").clicked() {
                                關閉 = true;
                            }
                        });
                    });
                });
            if let Some(新) = 套用 {
                if 新.顏色.is_none() && !新.陰影 {
                    self.訊息樣式.remove(&序);
                } else {
                    self.訊息樣式.insert(序, 新);
                }
                關閉 = true;
            }
            if 關閉 {
                self.選取訊息 = None;
                self.樣式列位置 = None;
            }
        }

    }
}

/// 在`main()`呼叫eframe後，會接管主執行緒直至視窗關閉。
pub fn 啟動() -> 結局<()> {
    let 選項 = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 680.0])
            .with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };

    eframe::run_native(
        "馭笈 · 多後端對話",
        選項,
        Box::new(|cc| Ok(Box::new(GuiApp::new(cc)))),
    )
    .map_err(|e| format!("視窗啟動失敗：{}", e))?;
    Ok(())
}

#[cfg(test)]
mod 測試 {
    use super::*;

    #[test]
    fn 談資以shared_memory標籤注入() {
        let 結果 = 組裝系統提示詞("你是助手", "使用者偏好 Rust");
        assert!(結果.contains("<shared_memory>"));
        assert!(結果.contains("</shared_memory>"));
        assert!(結果.contains("使用者偏好 Rust"));
        assert!(結果.starts_with("你是助手"));
    }

    #[test]
    fn 空談資不注入標籤() {
        assert_eq!(組裝系統提示詞("你是助手", "   "), "你是助手");
        assert_eq!(組裝系統提示詞("", ""), "");
    }

    #[test]
    fn 訊息存檔往返不遺失() {
        let 原 = Message::起會("user", "測試內容");
        let (r, c, t, i) = 原.拆存檔();
        let 還原 = Message::由存檔(r, c, t, i);
        let (r2, c2, _, _) = 還原.拆存檔();
        assert_eq!(r2, "user");
        assert_eq!(c2.as_deref(), Some("測試內容"));
    }

    #[test]
    fn 無系統提示詞時僅有談資() {
        let 結果 = 組裝系統提示詞("", "背景脈絡");
        assert!(結果.starts_with("<shared_memory>"));
        assert!(!結果.contains("\n\n<shared_memory>"));
    }

    #[test]
    fn 目錄路徑正規化() {
        assert_eq!(正規目錄(r"D:\專案\資料"), "D:/專案/資料");
        assert_eq!(正規目錄("D:"), "D:/");
        assert_eq!(正規目錄("D:/"), "D:/");
        assert_eq!(正規目錄("D:/專案/"), "D:/專案");
        // 使用者可能直接輸入碟根
        assert_eq!(正規目錄(r"C:\"), "C:/");
        assert_eq!(正規目錄("c:"), "C:/");
        assert_eq!(正規目錄("  c:/  "), "C:/");
    }

    #[test]
    fn 上層目錄逐級回退() {
        assert_eq!(上層目錄("D:/專案/資料"), "D:/專案");
        assert_eq!(上層目錄("D:/專案"), "D:/");
        assert_eq!(上層目錄("D:/"), "D:/");
        assert_eq!(上層目錄("C:/Users/acer"), "C:/Users");
    }
}
