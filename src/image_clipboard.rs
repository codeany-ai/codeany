use std::{io::Cursor, path::PathBuf};

use gpui_kit::assets::IconName;
use gpui_kit::component::{WindowExt as _, menu::PopupMenu, notification::NotificationType};
use gpui_kit::*;
use image::{DynamicImage, ImageDecoder as _, ImageReader};

use crate::{i18n::t, style::menu_item_with_icon};

pub(crate) fn copy_image_menu(
    path: PathBuf,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu {
    move |menu, _, _| {
        let path = path.clone();
        menu.item(
            menu_item_with_icon(t("Copy Image"), IconName::Copy).on_click(move |_, window, cx| {
                let path = path.clone();
                window
                    .spawn(cx, async move |cx| {
                        let image = cx
                            .background_executor()
                            .spawn(async move { image_for_clipboard(std::fs::read(path)?) })
                            .await;
                        let _ = cx.update(|window, cx| match image {
                            Ok(image) => cx.write_to_clipboard(ClipboardItem::new_image(&image)),
                            Err(_) => window.push_notification(
                                (NotificationType::Error, t("Could not copy image")),
                                cx,
                            ),
                        });
                    })
                    .detach();
            }),
        )
    }
}

fn image_for_clipboard(bytes: Vec<u8>) -> anyhow::Result<Image> {
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let bytes = if reader.format() == Some(image::ImageFormat::Png) {
        reader.into_inner().into_inner()
    } else {
        let mut decoder = reader.into_decoder()?;
        image::Limits::default().reserve(decoder.total_bytes())?;
        let orientation = decoder.orientation()?;
        let mut image = DynamicImage::from_decoder(decoder)?;
        image.apply_orientation(orientation);
        let mut png = Cursor::new(Vec::new());
        image
            .into_rgba8()
            .write_to(&mut png, image::ImageFormat::Png)?;
        png.into_inner()
    };
    Ok(Image::from_bytes(ImageFormat::Png, bytes))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use gpui_kit::ImageFormat;

    use super::image_for_clipboard;

    #[test]
    fn clipboard_image_keeps_original_png_and_converts_webp_at_full_size() {
        let pixels = image::RgbaImage::from_pixel(512, 320, image::Rgba([25, 50, 75, 128]));
        let mut png = Cursor::new(Vec::new());
        pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let png = png.into_inner();
        let copied_png = image_for_clipboard(png.clone()).unwrap();
        assert_eq!(copied_png.format, ImageFormat::Png);
        assert_eq!(copied_png.bytes, png);

        let mut webp = Cursor::new(Vec::new());
        pixels
            .write_to(&mut webp, image::ImageFormat::WebP)
            .unwrap();
        let copied_webp = image_for_clipboard(webp.into_inner()).unwrap();
        assert_eq!(copied_webp.format, ImageFormat::Png);
        assert_eq!(
            image::load_from_memory(&copied_webp.bytes)
                .unwrap()
                .into_rgba8(),
            pixels
        );
    }
}
