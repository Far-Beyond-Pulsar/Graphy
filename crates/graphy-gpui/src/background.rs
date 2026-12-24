//! An optional host-provided canvas image, uploaded once for the shared device.

use gpui::{App, Global, RenderImage};
use std::{cell::RefCell, sync::Arc};

struct Background {
    image: fn(&App) -> Option<Arc<RenderImage>>,
    upload: RefCell<Option<Upload>>,
}

struct Upload {
    device: wgpu::Device,
    image: Arc<RenderImage>,
    view: wgpu::TextureView,
}

impl Global for Background {}

/// Provide the background for every graph canvas in this application.
pub fn install(image: fn(&App) -> Option<Arc<RenderImage>>, cx: &mut App) {
    cx.set_global(Background {
        image,
        upload: RefCell::default(),
    });
}

pub(crate) fn texture(
    cx: &App,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> Option<wgpu::TextureView> {
    let background = cx.try_global::<Background>()?;
    let mut upload = background.upload.borrow_mut();
    let Some(image) = (background.image)(cx) else {
        upload.take();
        return None;
    };
    if let Some(current) = upload.as_ref() {
        if Arc::ptr_eq(&current.image, &image) && &current.device == device {
            return Some(current.view.clone());
        }
    }

    let size = image.size(0);
    let (width, height) = (u32::from(size.width), u32::from(size.height));
    let limit = device.limits().max_texture_dimension_2d;
    if width == 0 || height == 0 || width > limit || height > limit {
        upload.take();
        return None;
    }
    let extent = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("graphy_canvas_background"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        image.as_bytes(0)?,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        extent,
    );
    let view = texture.create_view(&Default::default());
    *upload = Some(Upload {
        device: device.clone(),
        image,
        view: view.clone(),
    });
    Some(view)
}
