//! 界面配色。整体走浅色风格。

use gpui::{Hsla, rgb};

pub fn bg() -> Hsla {
    rgb(0xf4f6f9).into()
}

pub fn panel() -> Hsla {
    rgb(0xffffff).into()
}

pub fn border() -> Hsla {
    rgb(0xe3e6eb).into()
}

pub fn text() -> Hsla {
    rgb(0x1f2329).into()
}

pub fn text_muted() -> Hsla {
    rgb(0x8a9099).into()
}

pub fn accent() -> Hsla {
    rgb(0x2f6bff).into()
}

pub fn accent_hover() -> Hsla {
    rgb(0x1f56e0).into()
}

pub fn accent_soft() -> Hsla {
    rgb(0xe9f0ff).into()
}

pub fn danger() -> Hsla {
    rgb(0xe5484d).into()
}

pub fn danger_soft() -> Hsla {
    rgb(0xfdECEC).into()
}

pub fn success() -> Hsla {
    rgb(0x2fa36b).into()
}

pub fn warning() -> Hsla {
    rgb(0xc77700).into()
}

pub fn warning_soft() -> Hsla {
    rgb(0xfff6e5).into()
}

pub fn chip() -> Hsla {
    rgb(0xeef1f5).into()
}

pub fn input_bg() -> Hsla {
    rgb(0xffffff).into()
}
