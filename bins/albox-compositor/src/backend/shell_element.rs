//! What a backend draws: client surfaces, or the compositor-owned error screen.

use albox_compositor_core::error_screen::render_argb;
use albox_compositor_core::AlboxState;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{render_elements, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::utils::Transform;

render_elements! {
    pub ShellElement<=GlesRenderer>;
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    Error=MemoryRenderBufferRenderElement<GlesRenderer>,
}

/// The rasterised error screen, rebuilt only when the text or output size changes.
#[derive(Default)]
pub struct ErrorLayer {
    cached: Option<(String, (i32, i32), MemoryRenderBuffer)>,
}

impl ErrorLayer {
    /// The error screen as the only element while it is up, `None` otherwise
    /// (the caller then draws client surfaces).
    pub fn elements(
        &mut self,
        renderer: &mut GlesRenderer,
        state: &AlboxState,
        size: (i32, i32),
    ) -> Option<Vec<ShellElement>> {
        let Some(text) = state.error_text() else {
            self.cached = None;
            return None;
        };
        let stale = self
            .cached
            .as_ref()
            .map_or(true, |(t, s, _)| t != text || *s != size);
        if stale {
            let px = render_argb(text, size.0.max(1) as u32, size.1.max(1) as u32);
            let buffer = MemoryRenderBuffer::from_slice(
                &px,
                Fourcc::Argb8888,
                size,
                1,
                Transform::Normal,
                None,
            );
            self.cached = Some((text.to_owned(), size, buffer));
        }
        let buffer = &self.cached.as_ref().expect("cached above").2;
        MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            (0.0, 0.0),
            buffer,
            None,
            None,
            None,
            Kind::Unspecified,
        )
        .map(|element| vec![ShellElement::from(element)])
        .ok()
        .or_else(|| Some(Vec::new()))
    }
}
