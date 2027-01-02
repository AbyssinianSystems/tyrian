# Command set `tyrian`

Versions of Tyrian's commands, newest first. A bump is a planned change: hadal ADR-007, "Bumping a version", says what counts as one, and its pull request adds a line here with the class (additive, behaviour-change or breaking) and what the upgrade step does. `hadal commands` lists the commands with their parameters.

| Version | Class | Change |
| --- | --- | --- |
| 8 | additive | Selecting a part of the canvas: `tyrian.select_rectangle`, `tyrian.select_ellipse`, `tyrian.select_lasso`, `tyrian.select_all`, `tyrian.select_none`, `tyrian.invert_selection`, `tyrian.feather_selection`, `tyrian.grow_selection`, `tyrian.shrink_selection`, `tyrian.select_mask`, `tyrian.mask_from_selection`. `tyrian.fill` puts a colour on a layer or its mask. `tyrian.add_fill_layer` gets a mask if something is selected. Nothing to upgrade: files pinned at 1 to 7 select nothing, and run as before. |
| 7 | additive | `tyrian.place_image` adds a picture file as a layer. Nothing to upgrade: files pinned at 1 to 6 run as before. |
| 6 | additive | Copies, merging and locks: `tyrian.duplicate_layer`, `tyrian.merge_down`, `tyrian.merge_layers`, `tyrian.merge_group`, `tyrian.flatten`, `tyrian.set_layer_locked`, `tyrian.set_transparency_locked`. Several layers in one step: `tyrian.group_layers`, `tyrian.remove_layers`, `tyrian.move_layers`, `tyrian.move_layers_by`, `tyrian.set_layers_visible`, and a `how` parameter on `tyrian.select_layer`. Nothing to upgrade: files pinned at 1 to 5 run as before. |
| 5 | additive | The whole image: `tyrian.crop`, `tyrian.resize_canvas`, `tyrian.resize_image`, `tyrian.rotate_image`, `tyrian.flip_image`. `tyrian.reset_layer` goes back to where those put a layer. Nothing to upgrade: files pinned at 1 to 4 run as before. |
| 4 | additive | Where layers are on the canvas: `tyrian.move_layer_by`, `tyrian.scale_layer`, `tyrian.rotate_layer`, `tyrian.flip_layer`, `tyrian.reset_layer`. Nothing to upgrade: files pinned at 1 to 3 run as before. |
| 3 | additive | Layer masks: `tyrian.add_mask`, `tyrian.remove_mask`, `tyrian.invert_mask`, `tyrian.set_mask_enabled`, and a `mask` parameter on `tyrian.select_layer`. `brush.stroke` takes a `mask` of 0. Nothing to upgrade: files pinned at 1 or 2 run as before. |
| 2 | additive | Layer groups: `tyrian.add_group`, a `group` parameter on `tyrian.add_layer`, `tyrian.add_fill_layer` and `tyrian.move_layer`, and the blend mode `pass-through`. `tyrian.select_layer`. Nothing to upgrade: files pinned at 1 run as before. |
| 1 | | The first version. |

What holds for all of them:

- `tyrian.new` starts a transparent sRGB canvas with one empty layer, 8 or 16 bits per channel.
- `file.export` writes a PNG, JPEG, TIFF or WebP, as the file's extension says. The file has the document's depth and colour profile where the format can hold them:

  | Format | Depth | Transparency | Options |
  | --- | --- | --- | --- |
  | PNG (`.png`) | 8 or 16 bits | Yes | |
  | JPEG (`.jpg`, `.jpeg`) | 8 bits | No: `background` shows through, white if not given | `quality`, 90 if not given |
  | TIFF (`.tif`, `.tiff`) | 8 or 16 bits, or 32-bit float | Yes | |
  | WebP (`.webp`) | 8 bits | Yes | `quality`. Without it every pixel is kept |

- What an export converts, its message says: 16 bits per channel that became 8, 32-bit float that became 8 bits in sRGB, transparent parts that show the background. The document does not change.
- Colours that a PNG describes without a profile get one in the other formats that means the same. Two kinds have none there and become sRGB, which the message says: HDR colours, and greys with a profile of their own in a TIFF or WebP.
- An export is refused if it is a PNG of a 32-bit float document, or a PNG or JPEG of a document with a grey-only profile whose layers have colours. So is an option that the format does not take.
- `file.save_as` writes a Tyrian document, `.tyr`: the opened image, the edits with their undo history, the pictures its brushes use and that were placed in it, and the painted tiles (hadal ADR-063). The tiles are a cache, so that opening it does not paint the strokes again.
- `tyrian.place_image` adds a PNG, JPEG, TIFF or WebP file as a layer, in the middle of the canvas and at its own size. What reaches past the canvas is out of sight, and shows when the layer is moved or scaled. The layer is called after the file if `name` is empty. In the window, a file that is dropped on the canvas is placed.
- The document keeps a copy of a placed file, so the file can change or go. An exported recipe takes the copy along in the folder beside it.
- A placed picture with other colours or another depth than the document's is converted, and the message says so. Colours that the document cannot hold are lost, as are values above 1 of a 32-bit float picture whose colours or depth change. One whose colours cannot be converted is refused.
- A layer is named by its id. The opened image or the empty layer of a new canvas is 1, and each new layer gets the next number. Undoing an addition gives its number back, so a recipe names the right layers.
- In the window, the forms of these commands offer lists: `layer` the layers by name, with the selected one picked; `above` also the top and the bottom; `group` the groups; `mode` the blend modes. Recipes hold the id or the mode's own name.
- `above` says which layer another goes on top of: an id, 0 for the bottom or -1 for the top.
- A group is a layer with others in it, and has an id like any other. It hides, fades, blends, moves and is deleted with everything in it. A layer goes into a group by `above` a layer that is in it, or by `group` with `above` 0 (its bottom) or -1 (its top). A new group has the blend mode `pass-through`: its layers mix with what is below the group. With any other mode they mix on their own first.
- `tyrian.select_layer` picks the layer a person works on. It is not an edit: it is not in the history or in recipes, and no edit reads it. A new layer is selected, and undo brings back the selection from before the edit.
- A layer or a group can have one mask. A new one is white, which hides nothing. `tyrian.invert_mask` turns what it shows round, also what is painted on it later: black always hides. `tyrian.set_mask_enabled` switches it off without losing it.
- Adding a mask selects its layer with the mask to paint on. `tyrian.select_layer` picks the mask with `mask` true, and the layer's pixels without it.
- `tyrian.duplicate_layer` puts the copy above the layer, and above what is clipped to it. A group is copied with everything in it. The copy itself gets the first new id. It is not locked, also when the layer is; locks on layers inside a copied group stay.
- `layers` names several layers by their ids with commas between them, such as `2,5`, in any order. They keep the order they have. A layer in a group that is named too comes along with the group.
- A merge keeps the picture as it is, or is refused with the reason. `tyrian.merge_down` merges a layer with the one right below it, `tyrian.merge_layers` those it names, `tyrian.merge_group` what is in a group, and `tyrian.flatten` all that shows.
- Layers in the modes `normal` and `dissolve` can always be merged with each other. One in another mode mixes with everything below it, so it can only be merged when that comes along. Layers clipped to the lowest one that is merged, and what is in a group with a mode of its own, can have any mode: the merged layer keeps the mode, opacity and mask of the lowest one or the group.
- The merged layer has the id and the name of the lowest one, or of the group. A hidden layer is not merged by name: show it or delete it first. What is hidden inside a merged group goes, and so does every hidden layer with `tyrian.flatten`.
- A merge keeps what is on the canvas. What is past its edge, such as after `tyrian.crop`, goes. Undo brings everything back.
- A layer locked with `tyrian.set_layer_locked` takes no paint and no change, and cannot be moved on the canvas, merged or deleted, alone or with a group. A locked group protects everything in it, and nothing goes in or out. Hiding, renaming, copying and reordering a locked layer work. So do commands for the whole image, except `tyrian.flatten`.
- With `tyrian.set_transparency_locked`, paint stays on what is there: a stroke is painted as with the brush mode `inside`. Erasing and the mode `behind` are refused. The layer's mask is not protected by it.
- `tyrian.select_layer` with `how` at `also` selects one more layer, or no longer selects it, and with `through` all from the selected layer up to this one. The mouse paints only while one layer is selected.
- `tyrian.move_layer_by`, `tyrian.scale_layer`, `tyrian.rotate_layer` and `tyrian.flip_layer` change where a layer is on the canvas. (`tyrian.move_layer` changes which layers it is above.) Its mask goes along, and a group takes everything in it along. A fill layer is everywhere, so only its mask can.
- Scaling and turning keep the point `x`, `y` of the canvas in place, and a flip the line at `at`. They have no default. A `height` of 0 is the same factor as `width`. `degrees` go clockwise.
- The painted pixels do not change (hadal ADR-058). However often a layer is scaled and turned, the canvas is made from them in one step, with the `sampling` of the last change. Changes that undo each other leave nothing behind.
- `tyrian.reset_layer` undoes all scaling, turning and flipping of a layer. It stays where `tyrian.move_layer_by` put it, and what was done to the whole image stays too.
- `tyrian.crop`, `tyrian.resize_canvas`, `tyrian.resize_image`, `tyrian.rotate_image` and `tyrian.flip_image` change the canvas and take every layer, mask and stroke along. They need no layer.
- Nothing is lost by them. What `tyrian.crop` or a smaller canvas cuts off is out of sight, and shows again on a larger canvas. A crop may reach past the canvas, which adds empty space.
- `anchor` says what of the picture stays in place when the canvas changes size: `center` (the default), `top`, `bottom`, `left`, `right`, `top-left`, `top-right`, `bottom-left` or `bottom-right`.
- `tyrian.resize_image` keeps the proportions when only one of `width` and `height` is given.
- `tyrian.rotate_image` makes the canvas as large as the turned picture needs. The corners are empty.
- A canvas has at least one pixel and at most 134 megapixels.
- A selection is a part of the canvas, in whole or in part for each pixel (hadal ADR-069). Strokes and fills change a pixel as much as it is selected. Without a selection they can change all of it. Which layer is selected is something else.
- Each change of the selection is a step of the history. A stroke keeps to what was selected when it was painted, also when the selection changes later.
- `how` joins a shape with what is selected: `replace` (the default), `add`, `subtract` or `intersect`. Without a selection, `subtract` takes from the whole canvas, and `add` and `intersect` select the shape.
- `points` of `tyrian.select_lasso` are the corners, such as `10,10 90,10 50,80`: 3 to 32,768 of them, in canvas pixels. The last one joins the first.
- `tyrian.feather_selection` fades the edge over `radius` pixels to each side. `tyrian.grow_selection` and `tyrian.shrink_selection` move it by `radius`. The edge of the canvas is not an edge of the selection. A radius is at most 500, and large ones take seconds on a large picture.
- `tyrian.mask_from_selection` adds a mask that shows what is selected, and hides the rest. `tyrian.select_mask` selects what a layer's mask shows now, as much as it shows it, also when the mask is off.
- `tyrian.fill` covers the canvas or what is selected of it, and follows the same rules as a stroke: for masks, for locks, and for layers that are scaled or turned. A colour with an alpha goes on in part.
- `tyrian.crop` and the other commands for the whole image drop the selection.
- If a step leaves no pixel selected, its message says so: paint then changes nothing.
- Colours are sRGB. In a linear-light document they are converted. In one with another colour profile the numbers are used as they are, which is a little off.
- An edit the engine could not take, such as clipping the lowest layer, is refused and changes nothing.

Tyrian's documents also take the shell's command set `brush` (hadal `docs/commands/brush.md`). What `brush.stroke` does here:

- It paints on the pixels of the layer it names, hidden or not. Groups and fill layers have no pixels and are refused. With `mask` 0 it paints on the layer's mask, which groups and fill layers can have too.
- A layer or a mask that is scaled, turned or flipped is refused: a brush does not follow that yet. One that is only moved is fine. The same goes for a layer that changed with the whole image, except by a crop or a new canvas size: paint on a new layer then.
- A stroke ends at the edge of the canvas it was painted on, also when the canvas is larger later.
- On a mask only the brightness of a colour counts: black hides, white shows, and grey does so in part, as the plain sRGB number in every document. The eraser hides. The modes `behind` and `inside` are refused.
- With the mouse a stroke goes on the selected layer or its mask, whichever is picked. A mask that is switched off is refused, and a layer that does not show, itself or through its group, is refused.
- The strokes are part of the layer or the mask. Undo and redo put back the pixels that were there, from up to 512 MiB of them for each document. Past that a layer or a mask is painted again from its strokes, which looks the same and takes longer.
- `color` and `second_color` follow the rule for colours above.
- The pictures a brush names, for its tip or its grain, are files of up to 1024 x 1024 pixels. Light parts of the picture paint, dark and transparent ones do not. The document keeps a copy from the first stroke that uses one, so the file can change or go. An exported recipe has them in a folder beside it.
