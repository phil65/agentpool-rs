//! Full-size modal lightbox for inline assistant images and rendered Mermaid diagrams.

use std::sync::Arc;

use gpui_kit::{
    App, ClipboardEntry, ClipboardItem, Image, InteractiveElement as _, ObjectFit,
    ParentElement as _, Styled as _, StyledImage as _, TestSupportExt as _, Window,
    component::{
        ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _, button::*, h_flex,
    },
    div, img, px,
};

/// Open a modal dialog previewing `image` at full size with Copy Image and Save actions.
pub(crate) fn open_image_lightbox(
    title: impl Into<String>,
    image: Arc<Image>,
    suggested_filename: impl Into<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = title.into();
    let suggested_name = suggested_filename.into();

    window.open_dialog(cx, move |dialog, _window, cx| {
        let img_preview = Arc::clone(&image);
        let img_for_copy = Arc::clone(&image);
        let img_for_save = Arc::clone(&image);
        let name_for_save = suggested_name.clone();

        dialog
            .title(title.clone())
            .width(px(860.))
            .keyboard(true)
            .overlay_closable(true)
            .child(
                div()
                    .id("image-lightbox")
                    .test_support()
                    .w_full()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        img(img_preview)
                            .max_w(px(800.))
                            .max_h(px(560.))
                            .object_fit(ObjectFit::Contain)
                            .rounded_md(),
                    ),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("lightbox-copy-image")
                                    .small()
                                    .outline()
                                    .cursor_pointer()
                                    .icon(Icon::new(IconName::Copy))
                                    .label("Copy image")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::from(
                                            ClipboardEntry::Image((*img_for_copy).clone()),
                                        ));
                                    }),
                            )
                            .child(
                                Button::new("lightbox-save-image")
                                    .small()
                                    .outline()
                                    .cursor_pointer()
                                    .icon(Icon::new(gpui_kit::assets::IconName::FileDown))
                                    .label("Save...")
                                    .on_click(move |_, _, cx| {
                                        let bytes = img_for_save.bytes().to_vec();
                                        let dir = std::env::current_dir()
                                            .unwrap_or_else(|_| std::env::temp_dir());
                                        let rx =
                                            cx.prompt_for_new_path(&dir, Some(&name_for_save));
                                        cx.spawn(async move |cx| {
                                            if let Ok(Ok(Some(dest))) = rx.await {
                                                let _ = cx
                                                    .background_executor()
                                                    .spawn(async move {
                                                        crate::persistence::write_atomic(
                                                            &dest, &bytes,
                                                        )
                                                    })
                                                    .await;
                                            }
                                        })
                                        .detach();
                                    }),
                            ),
                    )
                    .child(
                        Button::new("lightbox-close")
                            .small()
                            .primary()
                            .cursor_pointer()
                            .label("Close")
                            .on_click(|_, window, cx| {
                                window.close_dialog(cx);
                            }),
                    ),
            )
    });
}
