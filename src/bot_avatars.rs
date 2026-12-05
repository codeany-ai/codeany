//! CodeAny's built-in foreground animal & Chinese Zodiac bot logos.
//!
//! Each avatar is a clean foreground-colored silhouette (no box background)
//! with crisp white negative-space features, stored in `Bot.avatar` as
//! `"mascot:<shape>:<color>"` so legacy emoji avatars keep working unchanged.

#[cfg(feature = "app")]
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

#[cfg(feature = "app")]
use gpui_kit::{Hsla, Image, ImageFormat, Rgba};

pub const PREFIX: &str = "mascot:";

/// Row layout for the avatar picker grid (6 + 6 + 6 = 18).
/// Row 1: CodeAny originals; Rows 2–3: the 12 Chinese Zodiac animals.
pub const SHAPE_ROWS: [std::ops::Range<usize>; 3] = [0..6, 6..12, 12..18];

/// Row layout for the foreground theme color swatches (6 + 6 = 12).
pub const COLOR_ROWS: [std::ops::Range<usize>; 2] = [0..6, 6..12];

/// One built-in foreground mascot on a 64×64 canvas.
#[derive(Clone, Copy, Debug)]
pub struct AvatarShape {
    pub id: &'static str,
    /// Single-path outer silhouette (filled with theme color and stroked for the
    /// die-cut sticker outline when selected).
    pub silhouette: &'static str,
    /// White facial details; `{fill}` placeholders are replaced with the active
    /// theme fill color for pupils/nostrils.
    pub details: &'static str,
}

/// One built-in foreground theme color swatch.
#[derive(Clone, Copy, Debug)]
pub struct ThemeColor {
    pub id: &'static str,
    pub hex: &'static str,
    pub rgb: u32,
}

pub const SHAPES: [AvatarShape; 18] = [
    // ---- Row 1: CodeAny Originals ----
    AvatarShape {
        id: "bird",
        silhouette: "M9.6 43.2c2.4-2.0 4.0-4.6 4.4-7.4-2.2-2.7-3.1-5.8-2.6-9.3 3.4 2.3 6.4 3.6 10.4 4.0 1.0-8.6 6.3-14.5 14.6-14.5 5.6 0 9.9 2.7 12.5 7.1l5.5 3.5-5.7 3.6c-2.3 9.7-9.8 16.5-20.2 16.5-4.0 0-7.8-1.0-11.1-2.7l-7.8 0.3c-0.7 0-0.8-0.6 0-1.1Z",
        details: r##"<path d="M38.0 21.8 43.2 25.5 38.0 29.2" fill="none" stroke="#ffffff" stroke-width="3.6" stroke-linecap="round" stroke-linejoin="round"/>"##,
    },
    AvatarShape {
        id: "bot",
        silhouette: "M32 10.5a3.2 3.2 0 0 1 1.6 6V20h7.4a9 9 0 0 1 9 9v1.5h1.5a3 3 0 0 1 0 6H50v4.5a9 9 0 0 1-9 9H23a9 9 0 0 1-9-9v-4.5h-1.5a3 3 0 0 1 0-6H14V29a9 9 0 0 1 9-9h7.4v-3.5a3.2 3.2 0 0 1 1.6-6Z",
        details: r##"<rect x="22.8" y="28.5" width="4.4" height="9.2" rx="2.2" fill="#ffffff"/><rect x="36.8" y="28.5" width="4.4" height="9.2" rx="2.2" fill="#ffffff"/><path d="M27.6 42.2c1.4 1.8 2.9 2.5 4.4 2.5s3-.7 4.4-2.5" fill="none" stroke="#ffffff" stroke-width="2.6" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "cat",
        silhouette: "M13 35c0-6.5 1.4-12.5 2-18.8.2-2.6 2.9-3.9 5-2.3l7.2 5.4c3.1-.7 6.5-.7 9.6 0l7.2-5.4c2.1-1.6 4.8-.3 5 2.3.6 6.3 2 12.3 2 18.8 0 10.8-8.2 17.5-19 17.5S13 45.8 13 35Z",
        details: r##"<rect x="23" y="29.5" width="4.2" height="8" rx="2.1" fill="#ffffff"/><rect x="36.8" y="29.5" width="4.2" height="8" rx="2.1" fill="#ffffff"/><path d="M27.6 41.2c1.4 1.6 3 1.6 4.4 0 1.4 1.6 3 1.6 4.4 0" fill="none" stroke="#ffffff" stroke-width="2.6" stroke-linecap="round" stroke-linejoin="round"/><path d="M17.2 37.5h3.8M18 41.8l3.2-.6M46.8 37.5H43M46 41.8l-3.2-.6" stroke="#ffffff" stroke-width="2.1" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "panda",
        silhouette: "M16.5 13a7.2 7.2 0 0 1 6.8 4.9c2.7-1.1 5.6-1.7 8.7-1.7s6 .6 8.7 1.7a7.2 7.2 0 1 1 6.7 9.8c2.2 2.9 3.4 6.3 3.4 10 0 9.4-8.4 16.5-18.8 16.5S13.2 47.1 13.2 37.7c0-3.7 1.2-7.1 3.4-10A7.2 7.2 0 0 1 16.5 13Z",
        details: r##"<ellipse cx="24" cy="34.5" rx="5.2" ry="6.2" transform="rotate(-16 24 34.5)" fill="#ffffff"/><ellipse cx="40" cy="34.5" rx="5.2" ry="6.2" transform="rotate(16 40 34.5)" fill="#ffffff"/><circle cx="24.8" cy="34" r="2.3" fill="{fill}"/><circle cx="39.2" cy="34" r="2.3" fill="{fill}"/><ellipse cx="32" cy="41.5" rx="2.8" ry="2" fill="#ffffff"/><path d="M29 45.2c1.6 1.5 4.4 1.5 6 0" fill="none" stroke="#ffffff" stroke-width="2.3" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "fox",
        silhouette: "M14.5 28.5 13 13.8c-.2-2.6 2.5-4.1 4.7-2.7l9.8 6.4c2.9-.6 6.1-.6 9 0l9.8-6.4c2.2-1.4 4.9.1 4.7 2.7l-1.5 14.7c2.8 3.2 3.8 7.2 2.1 10.6-2.9 5.8-12 12.2-19.6 12.9-7.6-.7-16.7-7.1-19.6-12.9-1.7-3.4-.7-7.4 2.1-10.6Z",
        details: r##"<path d="M17.5 20.5 17 16.5l4.2 2.8Z" fill="#ffffff" opacity="0.88"/><path d="M46.5 20.5 47 16.5l-4.2 2.8Z" fill="#ffffff" opacity="0.88"/><rect x="22.8" y="29" width="4.2" height="7.8" rx="2.1" fill="#ffffff"/><rect x="37" y="29" width="4.2" height="7.8" rx="2.1" fill="#ffffff"/><path d="M29.2 40.5h5.6l-2.8 3.4Z" fill="#ffffff"/>"##,
    },
    AvatarShape {
        id: "bear",
        silhouette: "M17 13.2a7 7 0 0 1 6.7 5c2.6-1 5.4-1.6 8.3-1.6s5.7.6 8.3 1.6a7 7 0 1 1 6.7 9.6c2.2 2.8 3.5 6.2 3.5 9.8 0 9.4-8.3 16.4-18.5 16.4S13.5 47 13.5 37.6c0-3.6 1.3-7 3.5-9.8a7 7 0 0 1 0-14.6Z",
        details: r##"<circle cx="17.5" cy="20" r="2.7" fill="#ffffff" opacity="0.88"/><circle cx="46.5" cy="20" r="2.7" fill="#ffffff" opacity="0.88"/><circle cx="24.5" cy="31.5" r="2.6" fill="#ffffff"/><circle cx="39.5" cy="31.5" r="2.6" fill="#ffffff"/><ellipse cx="32" cy="40.8" rx="7.6" ry="5.6" fill="#ffffff"/><ellipse cx="32" cy="39" rx="2.7" ry="1.9" fill="{fill}"/><path d="M29.4 42.4c.9 1 1.8 1 2.6 0 .8 1 1.7 1 2.6 0" fill="none" stroke="{fill}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"##,
    },
    // ---- Row 2: Chinese Zodiac (鼠 牛 虎 兔 龙 蛇) ----
    AvatarShape {
        id: "mouse",
        silhouette: "M18.2 12a9.8 9.8 0 0 1 9.5 7.4c1.4-.3 2.8-.4 4.3-.4s2.9.1 4.3.4a9.8 9.8 0 1 1 9.8 12.1c1 2.2 1.6 4.6 1.6 7.1 0 7.5-7 14.4-15.7 14.4s-15.7-6.9-15.7-14.4c0-2.5.6-4.9 1.6-7.1A9.8 9.8 0 0 1 18.2 12Z",
        details: r##"<circle cx="18.2" cy="21.5" r="4.8" fill="#ffffff" opacity="0.9"/><circle cx="45.8" cy="21.5" r="4.8" fill="#ffffff" opacity="0.9"/><circle cx="25.5" cy="34.5" r="2.5" fill="#ffffff"/><circle cx="38.5" cy="34.5" r="2.5" fill="#ffffff"/><ellipse cx="32" cy="42" rx="3.4" ry="2.4" fill="#ffffff"/><path d="M20.5 40.5h4.2M21.2 44.2l3.8-.8M43.5 40.5h-4.2M42.8 44.2l-3.8-.8" stroke="#ffffff" stroke-width="2" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "ox",
        silhouette: "M13 13c-.8 5.8 1.4 10.6 5.6 13-1.4 2.4-2.1 5.2-2.1 8.2 0 10.2 6.8 18.2 15.5 18.2s15.5-8 15.5-18.2c0-3-.7-5.8-2.1-8.2 4.2-2.4 6.4-7.2 5.6-13-2.4 4.2-5.6 6.4-9.8 6.8a18 18 0 0 0-18.4 0c-4.2-.4-7.4-2.6-9.8-6.8Z",
        details: r##"<circle cx="24.8" cy="31" r="2.6" fill="#ffffff"/><circle cx="39.2" cy="31" r="2.6" fill="#ffffff"/><rect x="21.5" y="37.5" width="21" height="11.5" rx="5.75" fill="#ffffff"/><circle cx="27.5" cy="43.2" r="2.1" fill="{fill}"/><circle cx="36.5" cy="43.2" r="2.1" fill="{fill}"/>"##,
    },
    AvatarShape {
        id: "tiger",
        silhouette: "M16.8 14a6.8 6.8 0 0 1 6.5 4.8c2.7-1 5.6-1.5 8.7-1.5s6 .5 8.7 1.5a6.8 6.8 0 1 1 6.5 9.4c2.4 2.8 3.8 6.3 3.8 10 0 9.4-8.5 16.2-19 16.2S13 47.6 13 38.2c0-3.7 1.4-7.2 3.8-10A6.8 6.8 0 0 1 16.8 14Z",
        details: r##"<path d="M27.5 22.2h9M28.5 26.2h7M32 20v8.2" stroke="#ffffff" stroke-width="2.3" stroke-linecap="round"/><circle cx="24" cy="34.2" r="2.6" fill="#ffffff"/><circle cx="40" cy="34.2" r="2.6" fill="#ffffff"/><path d="M29.4 39.2h5.2l-2.6 2.9Z" fill="#ffffff"/><path d="M28 44.2c1.3 1.4 2.7 1.4 4 0 1.3 1.4 2.7 1.4 4 0" fill="none" stroke="#ffffff" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"/><path d="M15.8 35.5h4.2M16.5 40h4M48.2 35.5H44M47.5 40h-4" stroke="#ffffff" stroke-width="2.1" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "rabbit",
        silhouette: "M21.8 26.5c-2.4-6.6-3.6-15.6.2-17.2 3.8-1.6 6.6 5.6 8 13.4 1.4-.2 2.8-.2 4.2 0 1.6-7.6 5.6-14.2 9.2-12.2 3.6 2 .8 10.4-1.8 16.4 4.8 2.8 7.8 7.2 7.8 12.2 0 8.4-7.8 14.4-17.4 14.4S14.6 47.5 14.6 39.1c0-5 2.8-9.6 7.2-12.6Z",
        details: r##"<path d="M23.8 14.8c.9 2.5 1.8 5.8 2.2 8.2" stroke="#ffffff" stroke-width="2.4" stroke-linecap="round" opacity="0.9"/><path d="M40.8 15.8c-.8 2.4-1.8 5.2-2.6 7.4" stroke="#ffffff" stroke-width="2.4" stroke-linecap="round" opacity="0.9"/><rect x="23.2" y="32.5" width="4" height="7.6" rx="2" fill="#ffffff"/><rect x="36.8" y="32.5" width="4" height="7.6" rx="2" fill="#ffffff"/><path d="M28.6 43.4c1.6 1.5 5.2 1.5 6.8 0" fill="none" stroke="#ffffff" stroke-width="2.5" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "dragon",
        silhouette: "M20 11.5c1.5 0 2.8 1.2 2.8 2.8v2.6l2.4 3.4c2.1-.6 4.4-.9 6.8-.9s4.7.3 6.8.9l2.4-3.4v-2.6a2.8 2.8 0 1 1 5.6 0v3.8c0 1.1-.4 2.1-1.1 2.9l-2 2.2c2.2 1.6 4 3.6 5.1 6.1l2.8.8a2.6 2.6 0 0 1 .4 4.8l-2.1 1c.1.7.1 1.4.1 2.1 0 9-8.1 15.5-18 15.5S14 47 14 38c0-.7 0-1.4.1-2.1l-2.1-1a2.6 2.6 0 0 1 .4-4.8l2.8-.8c1.1-2.5 2.9-4.5 5.1-6.1l-2-2.2a4.3 4.3 0 0 1-1.1-2.9v-3.8c0-1.6 1.3-2.8 2.8-2.8Z",
        details: r##"<rect x="22.8" y="28.5" width="4.4" height="8" rx="2.2" fill="#ffffff"/><rect x="36.8" y="28.5" width="4.4" height="8" rx="2.2" fill="#ffffff"/><circle cx="27.8" cy="40.5" r="2.1" fill="#ffffff"/><circle cx="36.2" cy="40.5" r="2.1" fill="#ffffff"/><path d="M25.5 45.2c2.2 2 10.8 2 13 0" fill="none" stroke="#ffffff" stroke-width="2.4" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "snake",
        silhouette: "M31 12.5c9.8 0 16.5 5.4 16.5 12.4 0 5.1-3.6 9-9.1 10.8 5.2 1.2 9.4 3.9 10.6 7.5 1.8-.3 3.7-1.4 4.5-3.4.9 4.5-.8 9.2-5.4 10.8-4.2 1.5-10.3 2.4-17.1 2.4-10.6 0-18-3.4-18-8.6 0-3.8 3.6-6.9 8.8-8.3-4.6-2.1-7.3-5.9-7.3-11.2 0-7 6.7-12.4 16.5-12.4Z",
        details: r##"<rect x="22.5" y="20.2" width="4.4" height="7.6" rx="2.2" fill="#ffffff"/><rect x="35.1" y="20.2" width="4.4" height="7.6" rx="2.2" fill="#ffffff"/><path d="M26.5 31.2c2 1.5 7 1.5 9 0" fill="none" stroke="#ffffff" stroke-width="2.3" stroke-linecap="round"/><path d="M31 32.4v4.4m0 0-2.1 2.1m2.1-2.1 2.1 2.1" fill="none" stroke="#ffffff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/><path d="M19.5 45.2c5.5 2 17.5 2 23 0" fill="none" stroke="#ffffff" stroke-width="2.3" stroke-linecap="round" opacity="0.8"/>"##,
    },
    // ---- Row 3: Chinese Zodiac (马 羊 猴 鸡 狗 猪) ----
    AvatarShape {
        id: "horse",
        silhouette: "M27.5 11.5c2.2 0 4.8 3 6.2 6.8 4.4.8 8.3 3.4 11.2 7.5l6.6 6.8c2.6 2.7 2.2 7.1-.8 9.2-2.7 1.9-6.4 1.6-9.2-.4l-3.7-2.6c-.4 4.8-1.2 9.4-1.8 12.7H17.2c-1.8-4.5-3.4-10.5-3.4-16.5 0-8.6 4.1-16.5 10.6-19.8-.2-2.3.9-3.7 3.1-3.7Z",
        details: r##"<path d="M22.2 21.8c-2.6 2.8-4.2 6.8-4.4 11.4m4.6-6.2c-1.6 2.2-2.6 5.2-2.8 8.4" fill="none" stroke="#ffffff" stroke-width="2.5" stroke-linecap="round" opacity="0.85"/><rect x="33.5" y="23.5" width="4.2" height="7.6" rx="2.1" transform="rotate(-12 35.6 27.3)" fill="#ffffff"/><circle cx="47.2" cy="36.2" r="2.2" fill="#ffffff"/>"##,
    },
    AvatarShape {
        id: "sheep",
        silhouette: "M32 11.5a6.8 6.8 0 0 1 6.2 4 6.6 6.6 0 0 1 9.5 6.8 6.4 6.4 0 0 1 2 7.8c3.8 1.2 5.4 4.2 4.3 6.9-1 2.5-3.9 3.1-6.5 1.8-1.4 7.7-7.7 13.4-15.5 13.4s-14.1-5.7-15.5-13.4c-2.6 1.3-5.5.7-6.5-1.8-1.1-2.7.5-5.7 4.3-6.9a6.4 6.4 0 0 1 2-7.8 6.6 6.6 0 0 1 9.5-6.8 6.8 6.8 0 0 1 6.2-4Z",
        details: r##"<path d="M20.2 35c0-5.8 5.2-9.6 11.8-9.6s11.8 3.8 11.8 9.6c0 7.2-5.2 12.6-11.8 12.6S20.2 42.2 20.2 35Z" fill="#ffffff"/><circle cx="27" cy="34.8" r="2.4" fill="{fill}"/><circle cx="37" cy="34.8" r="2.4" fill="{fill}"/><path d="M28.8 40.6c1.5 1.6 4.9 1.6 6.4 0" fill="none" stroke="{fill}" stroke-width="2.3" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "monkey",
        silhouette: "M13 24.5a6.6 6.6 0 0 1 5.4 2.8c2.6-6.2 7.8-10.3 13.6-10.3s11 4.1 13.6 10.3a6.6 6.6 0 1 1 1.8 11.7c-2.2 7.5-8.4 13-15.4 13s-13.2-5.5-15.4-13A6.6 6.6 0 0 1 13 24.5Z",
        details: r##"<path d="M25.2 24.2a6.8 6.8 0 0 1 6.8 4.4 6.8 6.8 0 0 1 13.4 2.4c0 2.5-.9 4.7-2.4 6.3 1.4 1.5 2.2 3.3 2.2 5.2 0 4.8-5.9 8.2-13.2 8.2s-13.2-3.4-13.2-8.2c0-1.9.8-3.7 2.2-5.2-1.5-1.6-2.4-3.8-2.4-6.3a6.8 6.8 0 0 1 6.6-6.8Z" fill="#ffffff"/><circle cx="26.5" cy="32" r="2.4" fill="{fill}"/><circle cx="37.5" cy="32" r="2.4" fill="{fill}"/><path d="M27.6 41.2c2.2 2.2 6.6 2.2 8.8 0" fill="none" stroke="{fill}" stroke-width="2.4" stroke-linecap="round"/>"##,
    },
    AvatarShape {
        id: "rooster",
        silhouette: "M24 12.8a4.6 4.6 0 0 1 4.6 2.9 4.8 4.8 0 0 1 9-.2 4.4 4.4 0 0 1 6.1 5.5c4.7 3 7.8 8.2 7.8 14.5 0 10-8.6 17.5-19.5 17.5S12.5 45.5 12.5 35.5c0-6.5 3.4-12 8.4-15A4.6 4.6 0 0 1 24 12.8Z",
        details: r##"<rect x="22.4" y="29" width="4.4" height="7.8" rx="2.2" fill="#ffffff"/><rect x="37.2" y="29" width="4.4" height="7.8" rx="2.2" fill="#ffffff"/><path d="M27.4 39 32 45.2 36.6 39Z" fill="#ffffff"/><circle cx="32" cy="47.4" r="2.1" fill="#ffffff" opacity="0.88"/>"##,
    },
    AvatarShape {
        id: "dog",
        silhouette: "M20.8 16.2c3.5-1.5 7.3-2.2 11.2-2.2s7.7.7 11.2 2.2c5.4 2.2 10.2 8.6 10.6 16.8.3 4.8-2.6 8.2-6 7.4-.9 7.8-7.4 13.6-15.8 13.6S17.1 48.2 16.2 40.4c-3.4.8-6.3-2.6-6-7.4.4-8.2 5.2-14.6 10.6-16.8Z",
        details: r##"<path d="M16.6 26.8c-1.4 3.4-1.8 7.2-1.2 10.4" fill="none" stroke="#ffffff" stroke-width="2.4" stroke-linecap="round" opacity="0.7"/><path d="M47.4 26.8c1.4 3.4 1.8 7.2 1.2 10.4" fill="none" stroke="#ffffff" stroke-width="2.4" stroke-linecap="round" opacity="0.7"/><circle cx="25" cy="30.2" r="2.7" fill="#ffffff"/><circle cx="39" cy="30.2" r="2.7" fill="#ffffff"/><ellipse cx="32" cy="38.2" rx="3.8" ry="2.7" fill="#ffffff"/><path d="M27.4 43.6c1.5 1.7 3.1 1.7 4.6 0 1.5 1.7 3.1 1.7 4.6 0" fill="none" stroke="#ffffff" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"/>"##,
    },
    AvatarShape {
        id: "pig",
        silhouette: "M14.5 16c2.6-1.4 6.2.2 8.8 3 2.7-1.1 5.6-1.7 8.7-1.7s6 .6 8.7 1.7c2.6-2.8 6.2-4.4 8.8-3 2.4 1.3 2.4 5.8.2 10.6 1.5 2.7 2.3 5.8 2.3 9.1 0 9.6-8.9 16.8-20 16.8S12 45.3 12 35.7c0-3.3.8-6.4 2.3-9.1-2.2-4.8-2.2-9.3.2-10.6Z",
        details: r##"<circle cx="24" cy="29.5" r="2.6" fill="#ffffff"/><circle cx="40" cy="29.5" r="2.6" fill="#ffffff"/><ellipse cx="32" cy="39.8" rx="9.2" ry="6.6" fill="#ffffff"/><ellipse cx="28.2" cy="39.8" rx="2.1" ry="3.1" fill="{fill}"/><ellipse cx="35.8" cy="39.8" rx="2.1" ry="3.1" fill="{fill}"/>"##,
    },
];

pub const COLORS: [ThemeColor; 12] = [
    ThemeColor { id: "ink", hex: "#18181b", rgb: 0x18181b },
    ThemeColor { id: "brown", hex: "#9c6334", rgb: 0x9c6334 },
    ThemeColor { id: "red", hex: "#ef3348", rgb: 0xef3348 },
    ThemeColor { id: "orange", hex: "#ff6b1a", rgb: 0xff6b1a },
    ThemeColor { id: "amber", hex: "#f59e0b", rgb: 0xf59e0b },
    ThemeColor { id: "yellow", hex: "#eab308", rgb: 0xeab308 },
    ThemeColor { id: "green", hex: "#16b864", rgb: 0x16b864 },
    ThemeColor { id: "teal", hex: "#0fb59d", rgb: 0x0fb59d },
    ThemeColor { id: "blue", hex: "#257eff", rgb: 0x257eff },
    ThemeColor { id: "purple", hex: "#8b5cf6", rgb: 0x8b5cf6 },
    ThemeColor { id: "pink", hex: "#f23d95", rgb: 0xf23d95 },
    ThemeColor { id: "gray", hex: "#858b97", rgb: 0x858b97 },
];

/// Vibrant color indices favored when picking a fresh default for a new bot.
const DEFAULT_COLORS: &[usize] = &[7, 4, 8, 3, 9, 6, 2, 10, 1, 5];

pub fn shape_by_id(id: &str) -> Option<&'static AvatarShape> {
    let canonical = match id {
        "bunny" => "rabbit",
        other => other,
    };
    SHAPES.iter().find(|s| s.id == canonical)
}

pub fn color_by_id(id: &str) -> Option<&'static ThemeColor> {
    let canonical = match id {
        "black" => "ink",
        "honey" => "amber",
        "apricot" => "orange",
        "coral" => "red",
        "rose" => "pink",
        "lavender" => "purple",
        "sky" => "blue",
        "mint" => "teal",
        "sage" => "green",
        "cocoa" => "brown",
        "cloud" | "slate" => "gray",
        other => other,
    };
    COLORS.iter().find(|c| c.id == canonical)
}

pub fn default_shape() -> &'static AvatarShape {
    &SHAPES[0] // bird
}

pub fn default_color() -> &'static ThemeColor {
    &COLORS[7] // teal
}

/// Encode a shape and theme color into `Bot.avatar`.
pub fn encode(shape_id: &str, color_id: &str) -> String {
    format!("{PREFIX}{shape_id}:{color_id}")
}

/// Parse a `"mascot:<shape>:<color>"` string back into a shape and color.
pub fn parse(avatar: &str) -> Option<(&'static AvatarShape, &'static ThemeColor)> {
    let rest = avatar.strip_prefix(PREFIX)?;
    let (shape_id, color_id) = rest.split_once(':')?;
    let shape = shape_by_id(shape_id).unwrap_or_else(default_shape);
    let color = color_by_id(color_id).unwrap_or_else(default_color);
    Some((shape, color))
}

/// A fresh built-in animal + vibrant foreground color for a newly opened Create Bot dialog.
pub fn pick_default(seed: usize) -> (&'static AvatarShape, &'static ThemeColor) {
    let shape = &SHAPES[seed % SHAPES.len()];
    let color = &COLORS[DEFAULT_COLORS[(seed / SHAPES.len()).wrapping_add(seed) % DEFAULT_COLORS.len()]];
    (shape, color)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AvatarStyle {
    /// Tight framing for sidebar rows, tabs, messages and hero preview.
    Compact { dark: bool },
    /// Slightly padded framing with a small rotation angle for live working animation.
    Tilted { dark: bool, deg: i8 },
    /// Padded framing in the picker grid so unselected and selected match scale.
    Picker { dark: bool },
    /// Padded framing in the picker grid with a die-cut sticker contour outline.
    PickerSelected { bg: String, border: String, dark: bool },
}

/// Render a foreground animal logo as an SVG string.
pub fn render_svg(shape: &AvatarShape, color: &ThemeColor, style: &AvatarStyle) -> String {
    let (view_box, dark, deg) = match style {
        AvatarStyle::Compact { dark } => ("6 6 52 52", *dark, 0i8),
        AvatarStyle::Tilted { dark, deg } => ("2 2 60 60", *dark, *deg),
        AvatarStyle::Picker { dark } | AvatarStyle::PickerSelected { dark, .. } => ("0 0 64 64", *dark, 0i8),
    };
    let fill = if dark && color.id == "ink" { "#2a2b32" } else { color.hex };
    let dark_rim = if dark && color.id == "ink" {
        format!(
            r##"<path d="{p}" fill="none" stroke="#4b4d58" stroke-width="2.4" stroke-linejoin="round"/>"##,
            p = shape.silhouette
        )
    } else {
        String::new()
    };
    let sticker = match style {
        AvatarStyle::PickerSelected { bg, border, .. } => format!(
            r#"<path d="{p}" fill="none" stroke="{border}" stroke-width="8.5" stroke-linejoin="round" stroke-linecap="round"/><path d="{p}" fill="none" stroke="{bg}" stroke-width="5.2" stroke-linejoin="round" stroke-linecap="round"/>"#,
            p = shape.silhouette,
        ),
        _ => String::new(),
    };
    let details = shape.details.replace("{fill}", fill);
    let inner = format!(
        r##"{sticker}{dark_rim}<path d="{p}" fill="{fill}"/>{details}"##,
        p = shape.silhouette,
    );
    let body = if deg != 0 {
        format!(r#"<g transform="rotate({deg} 32 32)">{inner}</g>"#)
    } else {
        inner
    };
    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{view_box}" width="128" height="128">{body}</svg>"#)
}

#[cfg(feature = "app")]
pub fn hsla_to_hex(color: Hsla) -> String {
    let rgba: Rgba = color.into();
    let r = (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Cached GPUI SVG image for a mascot shape + foreground color + style.
#[cfg(feature = "app")]
pub fn image(shape: &AvatarShape, color: &ThemeColor, style: AvatarStyle) -> Arc<Image> {
    static CACHE: OnceLock<Mutex<HashMap<(&'static str, &'static str, AvatarStyle), Arc<Image>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let key = (shape.id, color.id, style);
    if let Some(img) = cache.lock().unwrap().get(&key) {
        return img.clone();
    }
    let svg = render_svg(shape, color, &key.2);
    let img = Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()));
    cache.lock().unwrap().insert(key, img.clone());
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_parses_mascot_avatars() {
        let encoded = encode("dragon", "teal");
        assert_eq!(encoded, "mascot:dragon:teal");
        let (shape, color) = parse(&encoded).expect("mascot parses");
        assert_eq!(shape.id, "dragon");
        assert_eq!(color.id, "teal");
        assert!(parse("🦊").is_none());
        let (fallback_shape, fallback_color) = parse("mascot:future:neon").expect("mascot fallback");
        assert_eq!(fallback_shape.id, default_shape().id);
        assert_eq!(fallback_color.id, default_color().id);
    }

    #[test]
    fn all_shapes_and_styles_render_valid_svg() {
        for shape in SHAPES {
            for color in COLORS {
                for style in [
                    AvatarStyle::Compact { dark: false },
                    AvatarStyle::Compact { dark: true },
                    AvatarStyle::Picker { dark: false },
                    AvatarStyle::PickerSelected {
                        bg: "#ffffff".into(),
                        border: "#bdbdc4".into(),
                        dark: false,
                    },
                ] {
                    let svg = render_svg(&shape, &color, &style);
                    assert!(
                        resvg::usvg::Tree::from_str(&svg, &resvg::usvg::Options::default()).is_ok(),
                        "invalid svg for {} {}",
                        shape.id,
                        color.id
                    );
                }
            }
        }
    }

    #[test]
    fn pick_default_cycles_across_shapes() {
        let (s0, _) = pick_default(0);
        let (s1, _) = pick_default(1);
        assert_ne!(s0.id, s1.id);
    }
}
