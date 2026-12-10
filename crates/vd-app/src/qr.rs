//! 把登录链接编码成二维码矩阵，由界面直接用色块绘制。

use qrcode::{Color, EcLevel, QrCode};

/// 二维码点阵。
pub struct QrMatrix {
    pub width: usize,
    /// 行优先存储，true 表示深色点。
    pub dark: Vec<bool>,
}

impl QrMatrix {
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        self.dark.get(y * self.width + x).copied().unwrap_or(false)
    }
}

/// 生成二维码，失败返回 None。
pub fn encode(text: &str) -> Option<QrMatrix> {
    let code = QrCode::with_error_correction_level(text, EcLevel::M).ok()?;
    let colors = code.to_colors();
    let width = (colors.len() as f64).sqrt().round() as usize;
    if width == 0 || width * width != colors.len() {
        return None;
    }
    Some(QrMatrix {
        width,
        dark: colors.iter().map(|c| *c == Color::Dark).collect(),
    })
}
