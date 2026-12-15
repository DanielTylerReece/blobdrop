//! A scrolled window whose natural height is its content's height at the width it gets.
//!
//! `ScrolledWindow` with `propagate-natural-height` asks its content for a height at no
//! particular width, so wrapped text counts as one line and a dialog comes out too short: its
//! last rows are cut although the window has room. This layout asks at the real width.

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use std::cell::{Cell, RefCell};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct FitHeight {
        pub body: RefCell<Option<glib::WeakRef<gtk::Widget>>>,
        /// The width of the last allocation (0 before the first).
        width: Cell<i32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FitHeight {
        const NAME: &'static str = "BlobdropFitHeight";
        type Type = super::FitHeight;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for FitHeight {}

    impl LayoutManagerImpl for FitHeight {
        fn request_mode(&self, _: &gtk::Widget) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(
            &self,
            widget: &gtk::Widget,
            orientation: gtk::Orientation,
            for_size: i32,
        ) -> (i32, i32, i32, i32) {
            let Some(scroll) = widget.first_child() else {
                return (0, 0, -1, -1);
            };
            if orientation == gtk::Orientation::Horizontal {
                let (min, nat, _, _) = scroll.measure(orientation, for_size);
                return (min, nat, -1, -1);
            }
            // A dialog asks at the width it wants, which a narrow window can't give: the
            // width of the last allocation is exact, and before the first the window's
            // width is the best guess.
            let width = match (self.width.get(), widget.root()) {
                (w, _) if w > 0 => w,
                (_, Some(root)) if for_size > 0 && root.width() > 0 => for_size.min(root.width()),
                _ => for_size,
            };
            let (min, _, _, _) = scroll.measure(orientation, width);
            let nat = self
                .body
                .borrow()
                .as_ref()
                .and_then(|b| b.upgrade())
                .map_or(min, |b| b.measure(orientation, width).1);
            (min, nat.max(min), -1, -1)
        }

        fn allocate(&self, widget: &gtk::Widget, width: i32, height: i32, baseline: i32) {
            if let Some(scroll) = widget.first_child() {
                scroll.allocate(width, height, baseline, None);
            }
            if self.width.replace(width) != width {
                // Measure again at this width, after this allocation.
                let w = widget.downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(w) = w.upgrade() {
                        w.queue_resize();
                    }
                });
            }
        }
    }
}

glib::wrapper! {
    pub struct FitHeight(ObjectSubclass<imp::FitHeight>)
        @extends gtk::LayoutManager;
}

/// `body` in a scrolled window, as high as `body` wants to be at its width; it scrolls when
/// the window has less room.
pub fn scrolled(body: &impl IsA<gtk::Widget>) -> gtk::Widget {
    let scroll = gtk::ScrolledWindow::builder()
        .child(body)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let layout: FitHeight = glib::Object::new();
    *layout.imp().body.borrow_mut() = Some(body.upcast_ref::<gtk::Widget>().downgrade());
    let holder = adw::Bin::builder().child(&scroll).build();
    holder.set_layout_manager(Some(layout));
    holder.upcast()
}
