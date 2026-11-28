use crate::core::image as raster;
use crate::core::{Color, Image, Rectangle, Size};
use crate::graphics;

use rustc_hash::{FxHashMap, FxHashSet};

use std::cell::RefCell;
use std::sync::Arc;

#[derive(Debug)]
pub struct Pipeline {
    cache: RefCell<Cache>,
}

impl Pipeline {
    pub fn new() -> Self {
        Self {
            cache: RefCell::new(Cache::default()),
        }
    }

    pub fn load(&self, handle: &raster::Handle) -> Result<raster::Allocation, raster::Error> {
        let mut cache = self.cache.borrow_mut();
        let pixmap = cache.load_pixmap(handle)?;

        #[allow(unsafe_code)]
        Ok(unsafe {
            raster::allocate(
                handle,
                Size::new(u32::from(pixmap.width()), u32::from(pixmap.height())),
            )
        })
    }

    pub fn dimensions(&self, handle: &raster::Handle) -> Option<Size<u32>> {
        let mut cache = self.cache.borrow_mut();
        let pixmap = cache.load_pixmap(handle).ok()?;

        Some(Size::new(
            u32::from(pixmap.width()),
            u32::from(pixmap.height()),
        ))
    }

    pub fn draw(
        &mut self,
        image: &Image,
        bounds: Rectangle,
        renderer: &mut vello_cpu::RenderContext,
        scale_factor: f32,
    ) {
        let render_key = RenderKey::new(
            image.handle.id(),
            image.filter_method,
            image.opacity,
            bounds.width,
            bounds.height,
        );

        let Ok(pixmap) = self.cache.borrow_mut().lookup(&image.handle, render_key) else {
            return;
        };

        let width = f32::from(pixmap.width());
        let height = f32::from(pixmap.height());
        let width_scale = bounds.width / width;
        let height_scale = bounds.height / height;

        let transform = vello_cpu::kurbo::Affine::translate(vello_cpu::kurbo::Vec2::new(
            -f64::from(width) / 2.0,
            -f64::from(height) / 2.0,
        ))
        .then_rotate(f64::from(image.rotation.0))
        .then_translate(vello_cpu::kurbo::Vec2::new(
            f64::from(width) / 2.0,
            f64::from(height) / 2.0,
        ))
        .then_scale_non_uniform(f64::from(width_scale), f64::from(height_scale))
        .then_translate(vello_cpu::kurbo::Vec2::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
        ))
        .then_scale(f64::from(scale_factor));

        let quality = match image.filter_method {
            raster::FilterMethod::Linear => vello_cpu::peniko::ImageQuality::Medium,
            raster::FilterMethod::Nearest => vello_cpu::peniko::ImageQuality::Low,
        };

        renderer.set_paint(vello_cpu::peniko::Brush::Image(
            vello_cpu::peniko::ImageBrush {
                image: vello_cpu::ImageSource::Pixmap(pixmap),
                sampler: vello_cpu::peniko::ImageSampler::new()
                    .with_quality(quality)
                    .with_alpha(image.opacity),
            },
        ));

        renderer.set_transform(transform);

        renderer.fill_rect(&crate::into_rect(Rectangle {
            x: 0.0,
            y: 0.0,
            width,
            height,
        }));

        renderer.reset_transform();
    }

    pub fn trim_cache(&mut self) {
        self.cache.borrow_mut().trim();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RenderKey {
    id: raster::Id,
    filter_method: raster::FilterMethod,
    opacity: u32,
    bounds_width: u32,
    bounds_height: u32,
}

impl RenderKey {
    fn new(
        id: raster::Id,
        filter_method: raster::FilterMethod,
        opacity: f32,
        bounds_width: f32,
        bounds_height: f32,
    ) -> Self {
        Self {
            id,
            filter_method,
            opacity: opacity.to_bits(),
            bounds_width: bounds_width.to_bits(),
            bounds_height: bounds_height.to_bits(),
        }
    }
}

#[derive(Debug, Default)]
struct Cache {
    images: FxHashMap<raster::Id, Arc<vello_cpu::Pixmap>>,
    entries: FxHashMap<RenderKey, Option<Entry>>,
    hits: FxHashSet<RenderKey>,
}

impl Cache {
    /// Load or retrieve the decoded pixmap for a handle, independently of
    /// any rendering parameters. Used by `load` and `dimensions`.
    pub fn load_pixmap(
        &mut self,
        handle: &raster::Handle,
    ) -> Result<Arc<vello_cpu::Pixmap>, raster::Error> {
        let id = handle.id();

        if let Some(pixmap) = self.images.get(&id) {
            return Ok(Arc::clone(pixmap));
        }

        let image = graphics::image::load(handle)?;

        if image.width() == 0 || image.height() == 0 {
            return Err(raster::Error::Empty);
        }

        let mut buffer = vello_cpu::Pixmap::new(image.width() as u16, image.height() as u16);

        for (i, pixel) in image.pixels().enumerate() {
            let [r, g, b, a] = pixel.0;

            let x = (i as u32 % image.width()) as u16;
            let y = (i as u32 / image.width()) as u16;

            let color = crate::into_color(Color::from_rgba8(r, g, b, f32::from(a) / 255.0))
                .premultiply()
                .to_rgba8();

            buffer.set_pixel(x, y, color);
        }

        let pixmap = Arc::new(buffer);
        let _ = self.images.insert(id, Arc::clone(&pixmap));

        Ok(pixmap)
    }

    /// Look up a cached pixmap for the given handle + render key.
    ///
    /// The render key binds the layout size, image identity, filter method,
    /// and opacity to the same cache identity so that changes in any of
    /// these parameters immediately invalidate the entry. The decoded
    /// pixmap is cloned per key to give the renderer a distinct `Arc`
    /// identity, preventing stale internally cached tiles from bleeding
    /// through when display parameters change.
    pub fn lookup(
        &mut self,
        handle: &raster::Handle,
        render_key: RenderKey,
    ) -> Result<Arc<vello_cpu::Pixmap>, raster::Error> {
        let _ = self.hits.insert(render_key);

        if let Some(Some(entry)) = self.entries.get(&render_key) {
            return Ok(Arc::clone(&entry.pixmap));
        }

        // Try to reuse the decoded pixmap if we already have it
        let pixmap = match self.load_pixmap(handle) {
            Ok(pixmap) => pixmap,
            Err(error) => {
                let _ = self.entries.insert(render_key, None);
                return Err(error);
            }
        };

        // Clone the pixmap data so each render key gets a distinct identity.
        // This ensures that changes in display size, filter method, or
        // opacity produce a fresh `Arc<Pixmap>`, preventing the renderer
        // from reusing internally cached tiles that are now stale.
        let mut buffer = vello_cpu::Pixmap::new(pixmap.width(), pixmap.height());
        buffer
            .data_mut()
            .copy_from_slice(pixmap.data());

        let fresh = Arc::new(buffer);

        let _ = self.entries.insert(render_key, Some(Entry {
            pixmap: Arc::clone(&fresh),
        }));

        Ok(fresh)
    }

    fn trim(&mut self) {
        self.entries.retain(|render_key, _| self.hits.contains(render_key));
        self.hits.clear();

        // Clean up orphaned image pixmaps that are no longer referenced
        // by any active render key.
        let active_ids: FxHashSet<raster::Id> =
            self.entries.keys().map(|k| k.id).collect();
        self.images.retain(|id, _| active_ids.contains(id));
    }
}

#[derive(Debug)]
struct Entry {
    pixmap: Arc<vello_cpu::Pixmap>,
}
