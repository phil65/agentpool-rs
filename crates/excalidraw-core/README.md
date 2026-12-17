# excalidraw-core

Excalidraw's data model, `.excalidraw` (JSON) format and hand-drawn ("rough") renderer, with
no UI toolkit. `render::shape::render_element` turns an element into drawables made of
move / line / cubic paths, to draw with any toolkit (agentpool-rs draws them with Rune).

- `core`: elements, scene, bindings (arrows glued to shapes), geometry, collision, lasso,
  operations (align, distribute, group, layers), text metrics, and a Mermaid flowchart to
  Excalidraw converter.
- `render`: the roughjs-style renderer (hachure, cross-hatch, zigzag and solid fills, seeded
  jitter, perfect-freehand strokes, arrowheads).
- Feature `export`: SVG and PNG export (`resvg`) and the bucket fill.

## Origin and licenses

`src/core` and `src/render` are from [gpui-excalidraw](https://github.com/LittleGuest/gpui-excalidraw)
by pujianquan, MIT (`LICENSE-gpui-excalidraw`), at commit `2641e1b`, without its GPUI editor
UI. Changes here: the crate root, the `fonts` module, the `export` feature, and Excalifont
left out (exports draw its text in Virgil).

The bundled Virgil font is under the SIL Open Font License 1.1
(<https://github.com/excalidraw/virgil>; the license text is embedded in the font file).
Excalifont is not bundled: its file says "All rights reserved" and carries no license.
