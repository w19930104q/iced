use crate::core::Size;
use crate::core::image;
use crate::graphics;
use crate::image::atlas::{self, Atlas};

use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::{Arc, Weak};

pub type Image = graphics::image::Buffer;

/// Entry in cache corresponding to an image handle
#[derive(Debug)]
pub enum Memory {
    /// Image data on host
    Host(Image),
    /// Storage entry
    Device {
        entry: atlas::Entry,
        bind_group: Option<Arc<wgpu::BindGroup>>,
        allocation: Option<Weak<image::Memory>>,
        render_key: Option<RenderKey>,
    },
    Error(image::Error),
}

impl Memory {
    pub fn load(handle: &image::Handle) -> Self {
        match graphics::image::load(handle) {
            Ok(image) => Self::Host(image),
            Err(error) => Self::Error(error),
        }
    }

    pub fn dimensions(&self) -> Size<u32> {
        match self {
            Memory::Host(image) => {
                let (width, height) = image.dimensions();

                Size::new(width, height)
            }
            Memory::Device { entry, .. } => entry.size(),
            Memory::Error(_) => Size::new(1, 1),
        }
    }

    pub fn host(&self) -> Option<Image> {
        match self {
            Memory::Host(image) => Some(image.clone()),
            Memory::Device { .. } | Memory::Error(_) => None,
        }
    }
}

/// A composite key that binds the image identity, layout size, and
/// rendering parameters together so that changes in display size,
/// filter method, or opacity immediately invalidate the cached entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RenderKey {
    /// The image handle id.
    pub id: image::Id,
    /// The filter method.
    pub filter_method: image::FilterMethod,
    /// Quantized opacity (bits representation).
    pub opacity: u32,
    /// Quantized display width (bits representation).
    pub bounds_width: u32,
    /// Quantized display height (bits representation).
    pub bounds_height: u32,
}

impl RenderKey {
    /// Creates a new [`RenderKey`] from the given parameters.
    pub fn new(
        id: image::Id,
        filter_method: image::FilterMethod,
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
pub struct Cache {
    map: FxHashMap<image::Id, Memory>,
    hits: FxHashSet<image::Id>,
    should_trim: bool,
}

impl Cache {
    pub fn get_mut(&mut self, handle: &image::Handle) -> Option<&mut Memory> {
        let _ = self.hits.insert(handle.id());

        self.map.get_mut(&handle.id())
    }

    pub fn insert(&mut self, handle: &image::Handle, memory: Memory) {
        let _ = self.map.insert(handle.id(), memory);
        let _ = self.hits.insert(handle.id());

        self.should_trim = true;
    }

    pub fn contains(&self, handle: &image::Handle) -> bool {
        self.map.contains_key(&handle.id())
    }

    /// Check whether the cached entry for `handle` matches `render_key`.
    /// Returns `true` when the cached entry is current; `false` when
    /// the render parameters have changed and the entry is stale.
    pub fn matches_render_key(
        &self,
        handle: &image::Handle,
        render_key: &RenderKey,
    ) -> bool {
        match self.map.get(&handle.id()) {
            Some(Memory::Device {
                render_key: cached_key,
                ..
            }) => cached_key.as_ref() == Some(render_key),
            _ => false,
        }
    }

    /// Invalidate the cached entry for the given handle so that it
    /// will be re-uploaded with the current render parameters.
    pub fn invalidate(&mut self, handle: &image::Handle, atlas: &mut Atlas) {
        if let Some(memory) = self.map.remove(&handle.id()) {
            if let Memory::Device { entry, .. } = memory {
                atlas.remove(&entry);
            }
        }
    }

    pub fn trim(&mut self, atlas: &mut Atlas, on_drop: impl Fn(Arc<wgpu::BindGroup>)) {
        // Only trim if new entries have landed in the `Cache`
        if !self.should_trim {
            return;
        }

        let hits = &self.hits;

        self.map.retain(|id, memory| {
            // Retain active allocations
            if let Memory::Device { allocation, .. } = memory
                && allocation
                    .as_ref()
                    .is_some_and(|allocation| allocation.strong_count() > 0)
            {
                return true;
            }

            let retain = hits.contains(id);

            if !retain {
                log::debug!("Dropping image allocation: {id:?}");

                if let Memory::Device {
                    entry, bind_group, ..
                } = memory
                {
                    if let Some(bind_group) = bind_group.take() {
                        on_drop(bind_group);
                    } else {
                        atlas.remove(entry);
                    }
                }
            }

            retain
        });

        self.hits.clear();
        self.should_trim = false;
    }
}
