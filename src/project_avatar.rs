//! Local project logos and their initials fallback in the sidebar.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui_kit::*;
use crate::threads::ProjectIcon;
use gpui_kit::component::ActiveTheme as _;

use crate::project_logo::{LogoFormat, decode_logo, logo_candidates};
pub use crate::project_logo::import_icon;

pub struct ProjectLogo;

impl Asset for ProjectLogo {
    type Source = PathBuf;
    type Output = Option<Arc<RenderImage>>;

    fn load(project: PathBuf, _: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        async move {
            logo_candidates(&project)
                .into_iter()
                .find_map(|(path, format)| load_logo(&path, format))
        }
    }
}

fn load_logo(path: &Path, format: LogoFormat) -> Option<Arc<RenderImage>> {
    Some(render_image(decode_logo(path, format)?))
}

fn render_image(mut pixels: image::RgbaImage) -> Arc<RenderImage> {
    // GPUI textures use BGRA.
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let frames = smallvec::SmallVec::from_buf([image::Frame::new(pixels)]);
    Arc::new(RenderImage::new(frames))
}

struct CustomProjectImage;

impl Asset for CustomProjectImage {
    type Source = String;
    type Output = Option<Arc<RenderImage>>;

    fn load(png: String, _: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        async move {
            if png.len() > 64 * 1024 {
                return None;
            }
            let pixels = crate::project_logo::decode_raster(STANDARD.decode(png).ok()?, LogoFormat::Png)?;
            Some(render_image(pixels))
        }
    }
}

#[derive(IntoElement)]
pub struct ProjectAvatar {
    pub project: PathBuf,
    pub name: SharedString,
    pub icon: Option<ProjectIcon>,
    pub size: Option<Rems>,
}

impl RenderOnce for ProjectAvatar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let size = self.size.map_or_else(|| avatar_size(cx), |size| size.to_pixels(cx.theme().font_size));
        let logo = match self.icon {
            Some(ProjectIcon::Emoji(emoji)) => {
                return div().size(size).flex_none().flex().items_center().justify_center()
                    .text_size(size * 0.72).line_height(size).child(emoji).into_any_element();
            }
            Some(ProjectIcon::Png(png)) => window.use_asset::<CustomProjectImage>(&png, cx).flatten(),
            None => window.use_asset::<ProjectLogo>(&self.project, cx).flatten(),
        };
        if let Some(logo) = logo {
            return img(logo)
                .size(size)
                .flex_none()
                .rounded((size * 0.23).min(px(5.)))
                .object_fit(ObjectFit::Contain)
                .into_any_element();
        }
        render_initials(&self.name, size)
    }
}

/// The first letters of two words ("codeany-desktop" → "CD"), or the
/// first and last of a single word ("nex" → "NX").
fn project_initials(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| c == '-' || c == '_' || c == '.' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .collect();
    let first = |w: &str| w.chars().next();
    let chars: Vec<char> = match words.as_slice() {
        [] => vec![],
        [one] => {
            let cs: Vec<char> = one.chars().filter(|c| c.is_alphanumeric()).collect();
            match cs.len() {
                0 => vec![],
                1 => vec![cs[0]],
                _ => vec![cs[0], cs[cs.len() - 1]],
            }
        }
        [a, b, ..] => first(a).into_iter().chain(first(b)).collect(),
    };
    let out: String = chars.into_iter().collect::<String>().to_uppercase();
    if out.is_empty() { "?".into() } else { out }
}

pub fn avatar_size(cx: &App) -> Pixels {
    (cx.theme().font_size * 1.55).max(px(18.))
}

fn render_initials(name: &str, size: Pixels) -> AnyElement {
    let hash = name
        .bytes()
        .fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619));
    let hue = (hash % 360) as f32 / 360.;
    let fg = hsla(hue, 0.65, 0.45, 1.);
    let bg = hsla(hue, 0.65, 0.55, 0.18);
    let initials = project_initials(name);
    div()
        .flex_none()
        .size(size)
        .rounded((size * 0.23).min(px(5.)))
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        // Small enough to leave room around two letters.
        .text_size(size * 0.42)
        .line_height(size)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg)
        .child(initials)
        .into_any_element()
}
