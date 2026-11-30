use gpui_kit::{AssetSource, assets::icon_assets};
use rust_embed::RustEmbed;

icon_assets!(
    ExtraIcons,
    [Pin, PinOff, ClipboardPaste, FileDown, FileCode]
);

#[derive(RustEmbed)]
#[folder = "./assets"]
#[include = "icons/**/*"]
#[exclude = "*.DS_Store"]
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(file) = Self::get(path) {
            return Ok(Some(file.data));
        }
        if let Some(icon) = ExtraIcons.load(path)? {
            return Ok(Some(icon));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        let mut items: Vec<gpui_kit::SharedString> = Self::iter()
            .filter(|p| p.starts_with(path))
            .map(Into::into)
            .collect();
        items.extend(ExtraIcons.list(path)?);
        items.extend(gpui_kit::assets::Assets.list(path)?);
        Ok(items)
    }
}
