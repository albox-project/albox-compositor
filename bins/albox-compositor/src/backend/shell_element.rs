//! What a backend draws: client surfaces, or the compositor-owned error screen.

use albox_compositor_core::error_screen::render_argb;
use albox_compositor_core::AlboxState;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{
    render_elements, Element, Id, Kind, RenderElement, UnderlyingStorage,
};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::utils::{Buffer, Physical, Point, Rectangle, Scale, Transform};

render_elements! {
    pub ShellElement<=GlesRenderer>;
    Surface=SurfaceElement,
    Error=MemoryRenderBufferRenderElement<GlesRenderer>,
}

/// A client surface. With `opaque` it counts as opaque whatever its format says,
/// so nothing beneath is drawn and a copy looks the same as direct scanout.
pub struct SurfaceElement {
    pub inner: WaylandSurfaceRenderElement<GlesRenderer>,
    pub opaque: bool,
}

impl Element for SurfaceElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if self.opaque {
            let size = self.inner.geometry(scale).size;
            return OpaqueRegions::from_slice(&[Rectangle::from_size(size)]);
        }
        self.inner.opaque_regions(scale)
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for SurfaceElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), GlesError> {
        self.inner.draw(frame, src, dst, damage, opaque_regions)
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        self.inner.underlying_storage(renderer)
    }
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
