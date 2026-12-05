//! Shows images embedded in split notes inside a `gtk::TextView`.
//!
//! Each image gets a placeholder widget anchored in the text. Reading,
//! downloading and decoding happen on a worker thread (`gio::spawn_blocking`)
//! and the finished texture is put into the placeholder back on the UI
//! thread. Results are cached per image, so re-rendering the notes (which
//! happens on every keystroke in the editor preview) does not load them again.

use std::{cell::RefCell, collections::HashMap, path::Path};

use gtk::{gdk, gio, glib, prelude::*, subclass::prelude::*};

use crate::note_images::{self, ImageSource};

const SLOT_CLASS: &str = "note-image";
const FALLBACK_WIDTH: i32 = 400;

#[derive(Clone)]
struct LoadedImage {
    texture: gdk::Texture,
    /// Size to show the image at, which can be smaller than the texture.
    width: i32,
    height: i32,
}

enum Entry {
    Ready(LoadedImage),
    Failed(String),
    /// Placeholders waiting for the image that is being loaded.
    Loading(Vec<glib::WeakRef<gtk::Box>>),
}

thread_local! {
    static CACHE: RefCell<HashMap<String, Entry>> = RefCell::new(HashMap::new());
}

/// Inserts the image `![alt](dest)` at `iter`, which is moved past it.
pub(super) fn insert_image(
    view: &gtk::TextView,
    iter: &mut gtk::TextIter,
    dest: &str,
    alt: &str,
    base_dir: Option<&Path>,
) {
    let anchor = view.buffer().create_child_anchor(iter);
    let slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    slot.add_css_class(SLOT_CLASS);
    slot.set_tooltip_text(Some(if alt.is_empty() { dest } else { alt }));
    view.add_child_at_anchor(&slot, &anchor);

    let Some(source) = ImageSource::resolve(dest, base_dir) else {
        show_error(&slot, alt, dest, "Unsupported image location");
        return;
    };
    let key = source.cache_key();
    let start_loading = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        match cache.get_mut(&key) {
            Some(Entry::Ready(image)) => {
                show_image(view, &slot, image);
                false
            }
            Some(Entry::Failed(error)) => {
                show_error(&slot, alt, dest, error);
                false
            }
            Some(Entry::Loading(waiting)) => {
                waiting.push(slot.downgrade());
                show_loading(&slot);
                false
            }
            None => {
                cache.insert(key.clone(), Entry::Loading(vec![slot.downgrade()]));
                show_loading(&slot);
                true
            }
        }
    });
    if !start_loading {
        return;
    }

    let alt = alt.to_owned();
    let dest = dest.to_owned();
    glib::MainContext::default().spawn_local(async move {
        let result = match gio::spawn_blocking(move || note_images::load(&source)).await {
            Ok(Ok(image)) => Ok(LoadedImage {
                texture: gdk::MemoryTexture::new(
                    image.width as i32,
                    image.height as i32,
                    gdk::MemoryFormat::R8g8b8a8,
                    &glib::Bytes::from_owned(image.rgba),
                    image.width as usize * 4,
                )
                .upcast(),
                width: image.display_width as i32,
                height: image.display_height as i32,
            }),
            Ok(Err(error)) => Err(format!("{error:#}")),
            Err(_) => Err("The image loader crashed".to_owned()),
        };
        if let Err(error) = &result {
            log::warn!("Could not load note image {dest}: {error}");
        }
        let entry = match &result {
            Ok(image) => Entry::Ready(image.clone()),
            Err(error) => Entry::Failed(error.clone()),
        };
        let waiting = CACHE.with(|cache| cache.borrow_mut().insert(key, entry));
        let Some(Entry::Loading(waiting)) = waiting else {
            return;
        };
        // Placeholders from notes that were re-rendered meanwhile are gone.
        for slot in waiting.iter().filter_map(glib::WeakRef::upgrade) {
            let Some(view) = slot
                .ancestor(gtk::TextView::static_type())
                .and_downcast::<gtk::TextView>()
            else {
                continue;
            };
            match &result {
                Ok(image) => show_image(&view, &slot, image),
                Err(error) => show_error(&slot, &alt, &dest, error),
            }
        }
    });
}

/// Keeps images no wider than the visible area when the view is resized.
/// Call once the view has been put into its `gtk::ScrolledWindow`.
pub(super) fn fit_images_to_width(view: &gtk::TextView) {
    let Some(adjustment) = view.hadjustment() else {
        return;
    };
    let weak_view = view.downgrade();
    adjustment.connect_page_size_notify(move |_| {
        let Some(view) = weak_view.upgrade() else {
            return;
        };
        let width = available_width(&view);
        let mut child = view.first_child();
        while let Some(widget) = child {
            if widget.has_css_class(SLOT_CLASS) {
                if let Some(image) = widget
                    .first_child()
                    .and_downcast::<gtk::Picture>()
                    .and_then(|picture| picture.paintable())
                    .and_downcast::<ScaledImage>()
                {
                    image.set_max_width(width);
                }
            }
            child = widget.next_sibling();
        }
    });
}

fn available_width(view: &gtk::TextView) -> i32 {
    let page = view.hadjustment().map_or(0.0, |adjustment| adjustment.page_size()) as i32;
    if page <= 0 {
        return FALLBACK_WIDTH;
    }
    (page - view.left_margin() - view.right_margin() - 4).max(32)
}

fn clear(slot: &gtk::Box) {
    while let Some(child) = slot.first_child() {
        slot.remove(&child);
    }
}

fn show_image(view: &gtk::TextView, slot: &gtk::Box, image: &LoadedImage) {
    clear(slot);
    let picture = gtk::Picture::for_paintable(&ScaledImage::new(image, available_width(view)));
    picture.set_content_fit(gtk::ContentFit::Contain);
    slot.append(&picture);
}

fn show_loading(slot: &gtk::Box) {
    clear(slot);
    let label = gtk::Label::new(Some("Loading image…"));
    label.add_css_class("dim-label");
    slot.append(&label);
}

fn show_error(slot: &gtk::Box, alt: &str, dest: &str, error: &str) {
    clear(slot);
    let name = if alt.is_empty() { dest } else { alt };
    let label = gtk::Label::new(Some(&format!("⚠ {name}")));
    label.add_css_class("dim-label");
    slot.set_tooltip_text(Some(&format!("{dest}\n{error}")));
    slot.append(&label);
}

glib::wrapper! {
    /// A texture whose natural size is capped at a maximum width, keeping its
    /// aspect ratio. `gtk::Picture` alone always asks for the full texture
    /// size, which `gtk::TextView` then grants.
    pub struct ScaledImage(ObjectSubclass<imp::ScaledImage>)
        @implements gdk::Paintable;
}

impl ScaledImage {
    fn new(loaded: &LoadedImage, max_width: i32) -> Self {
        let image: Self = glib::Object::new();
        let imp = image.imp();
        imp.texture.replace(Some(loaded.texture.clone()));
        imp.natural_size.set((loaded.width, loaded.height));
        imp.max_width.set(max_width);
        image
    }

    fn set_max_width(&self, max_width: i32) {
        if self.imp().max_width.replace(max_width) != max_width {
            self.invalidate_size();
        }
    }
}

mod imp {
    use std::cell::{Cell, RefCell};

    use gtk::{gdk, glib, prelude::*, subclass::prelude::*};

    #[derive(Default)]
    pub struct ScaledImage {
        pub texture: RefCell<Option<gdk::Texture>>,
        /// Size before fitting to `max_width`.
        pub natural_size: Cell<(i32, i32)>,
        pub max_width: Cell<i32>,
    }

    impl ScaledImage {
        fn size(&self) -> (i32, i32) {
            let (width, height) = self.natural_size.get();
            let max_width = self.max_width.get();
            if max_width <= 0 || width <= max_width {
                return (width, height);
            }
            let scaled_height = (height as f64 * max_width as f64 / width as f64).round();
            (max_width, (scaled_height as i32).max(1))
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ScaledImage {
        const NAME: &'static str = "LsoNoteScaledImage";
        type Type = super::ScaledImage;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for ScaledImage {}

    impl PaintableImpl for ScaledImage {
        fn intrinsic_width(&self) -> i32 {
            self.size().0
        }

        fn intrinsic_height(&self) -> i32 {
            self.size().1
        }

        fn intrinsic_aspect_ratio(&self) -> f64 {
            let (width, height) = self.size();
            if height == 0 {
                0.0
            } else {
                width as f64 / height as f64
            }
        }

        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            if let Some(texture) = &*self.texture.borrow() {
                texture.snapshot(snapshot, width, height);
            }
        }
    }
}
