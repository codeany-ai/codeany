//! A project's logo, found among its files and made into a small PNG: for
//! the sidebar here, and for the other devices that show the project.

use std::{
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use resvg::{tiny_skia, usvg};

use crate::threads::ProjectIcon;

const MAX_LOGO_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DIRECTORY_DEPTH: usize = 5;
pub const THUMBNAIL_SIZE: u32 = 72;

/// The kinds of file a logo is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogoFormat {
    Png,
    Jpeg,
    Webp,
    Svg,
    Ico,
}

impl LogoFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Svg => "svg",
            Self::Ico => "ico",
        }
    }
}

pub fn import_icon(path: &Path) -> Option<ProjectIcon> {
    let format = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => LogoFormat::Png,
        "jpg" | "jpeg" => LogoFormat::Jpeg,
        "webp" => LogoFormat::Webp,
        "svg" => LogoFormat::Svg,
        _ => return None,
    };
    let pixels = decode_logo(path, format)?;
    let mut png = Vec::new();
    pixels.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    Some(ProjectIcon::Png(STANDARD.encode(png)))
}

/// The project's logo as the sidebar shows it, encoded as a PNG: what another
/// device (the phone) shows for this project (`sync`'s `projects.logo`).
pub fn logo_png(project: &Path) -> Option<Vec<u8>> {
    let pixels = logo_candidates(project)
        .into_iter()
        .find_map(|(path, format)| decode_logo(&path, format))?;
    let mut png = Vec::new();
    pixels.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    Some(png)
}

pub fn decode_logo(path: &Path, format: LogoFormat) -> Option<image::RgbaImage> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_LOGO_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_LOGO_BYTES {
        return None;
    }
    let pixels = if format == LogoFormat::Svg {
        render_svg(&bytes)?
    } else {
        decode_raster(bytes, format)?
    };
    // Asset canvases can include transparent margins around the actual logo.
    // Fit the visible artwork into the avatar, preserving its aspect ratio.
    let (mut left, mut top) = (pixels.width(), pixels.height());
    let (mut right, mut bottom) = (0, 0);
    for (x, y, pixel) in pixels.enumerate_pixels() {
        if pixel.0[3] != 0 {
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + 1);
            bottom = bottom.max(y + 1);
        }
    }
    if left >= right || top >= bottom {
        return None;
    }
    let visible = image::imageops::crop_imm(&pixels, left, top, right - left, bottom - top);
    Some(image::DynamicImage::ImageRgba8(visible.to_image())
        .resize(THUMBNAIL_SIZE, THUMBNAIL_SIZE, image::imageops::FilterType::Lanczos3)
        .into_rgba8())
}

pub fn decode_raster(bytes: Vec<u8>, format: LogoFormat) -> Option<image::RgbaImage> {
    let format = image::ImageFormat::from_extension(format.extension())?;
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    Some(reader.decode().ok()?.into_rgba8())
}

fn render_svg(bytes: &[u8]) -> Option<image::RgbaImage> {
    // Logos are discovered automatically. SVGs can embed images but cannot open
    // other files through external references.
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| None),
            ..Default::default()
        },
        ..Default::default()
    };
    let tree = usvg::Tree::from_data(bytes, &options).ok()?;
    let size = tree.size();
    let thumbnail = tiny_skia::Size::from_wh(THUMBNAIL_SIZE as f32, THUMBNAIL_SIZE as f32)?;
    let target = size.scale_to(thumbnail).to_int_size();
    let mut pixmap = tiny_skia::Pixmap::new(target.width(), target.height())?;
    let transform = tiny_skia::Transform::from_scale(
        target.width() as f32 / size.width(),
        target.height() as f32 / size.height(),
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let rgba = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let color = pixel.demultiply();
            [color.red(), color.green(), color.blue(), color.alpha()]
        })
        .collect();
    image::RgbaImage::from_raw(target.width(), target.height(), rgba)
}

pub fn logo_candidates(project: &Path) -> Vec<(PathBuf, LogoFormat)> {
    let project_name = project
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let project_name = project_name.to_lowercase().replace('_', "-");
    // "codeany-mobile" may keep its logo as codeany.png.
    let base_name = ["-desktop", "-mobile", "-web", "-app", "-ios", "-android", "-cli"]
        .into_iter()
        .find_map(|suffix| project_name.strip_suffix(suffix))
        .unwrap_or(&project_name);
    let named_logos = [project_name.as_str(), base_name]
        .into_iter()
        .filter(|name| !name.is_empty())
        .flat_map(|name| {
            [
                name.to_owned(),
                format!("{name}-logo"),
                format!("{name}-icon"),
                format!("logo-{name}"),
            ]
        })
        .collect::<Vec<_>>();
    let generic_names = [
        "logo",
        "app-logo",
        "logomark",
        "logo-mark",
        "app-icon",
        "appicon",
        "icon",
        "favicon",
    ];

    let mut directories = vec![(project.to_path_buf(), 0)];
    let mut candidates = Vec::new();
    while let Some((dir, depth)) = directories.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if depth < MAX_DIRECTORY_DEPTH
                    && !matches!(
                        name.as_ref(),
                        "node_modules"
                            | "target"
                            | "vendor"
                            | "build"
                            | "dist"
                            | "generated"
                            | "test"
                            | "tests"
                            | "examples"
                    )
                    && (!name.starts_with('.') || name == ".github")
                {
                    directories.push((path, depth + 1));
                }
            } else if kind.is_file() {
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                let stem = stem.to_lowercase().replace('_', "-");
                let priority = if named_logos.contains(&stem) {
                    0
                } else if let Some(index) = generic_names.iter().position(|name| *name == stem) {
                    index + 1
                } else {
                    continue;
                };
                let format = match path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("png") => LogoFormat::Png,
                    Some("svg") => LogoFormat::Svg,
                    Some("webp") => LogoFormat::Webp,
                    Some("jpg" | "jpeg") => LogoFormat::Jpeg,
                    Some("ico") => LogoFormat::Ico,
                    _ => continue,
                };
                candidates.push((priority, depth, path, format));
            }
        }
    }
    candidates.sort_unstable_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    candidates
        .into_iter()
        .map(|(_, _, path, format)| (path, format))
        .collect()
}

