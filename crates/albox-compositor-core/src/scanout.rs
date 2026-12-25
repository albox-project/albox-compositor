//! Direct scanout: which client buffers the display may show without a GPU copy.
//!
//! The backend asks the hardware; the rules here are pure so the host tests can
//! check them.

use smithay::backend::allocator::format::FormatSet;
use smithay::backend::allocator::{Format, Fourcc, Modifier};
use smithay::utils::{Physical, Rectangle, Size};

/// Buffers the self-test holds at the same time: a client swapchain has up to four.
pub const SELF_TEST_BUFFERS: usize = 4;
/// Marked buffers one client can have alive.
pub const MAX_MARKED_PER_CLIENT: usize = 6;

const PAGE: u64 = 4096;
/// Memory a buffer may have after its last line (driver padding).
const MAX_PADDING: u64 = 64 * 1024;

const RGB_32BIT: [Fourcc; 12] = [
    Fourcc::Xrgb8888,
    Fourcc::Argb8888,
    Fourcc::Xbgr8888,
    Fourcc::Abgr8888,
    Fourcc::Rgbx8888,
    Fourcc::Rgba8888,
    Fourcc::Bgrx8888,
    Fourcc::Bgra8888,
    Fourcc::Xrgb2101010,
    Fourcc::Argb2101010,
    Fourcc::Xbgr2101010,
    Fourcc::Abgr2101010,
];

/// LINEAR 32-bit RGB formats that both the display plane and the renderer take.
/// The renderer must take them too, because every buffer can fall back to a copy.
pub fn scanout_formats(plane: &FormatSet, renderer: &FormatSet) -> Vec<Format> {
    RGB_32BIT
        .into_iter()
        .map(|code| Format {
            code,
            modifier: Modifier::Linear,
        })
        .filter(|format| plane.contains(format) && renderer.contains(format))
        .collect()
}

/// Run `import` [`SELF_TEST_BUFFERS`] times and hold every result until the end.
/// `import` makes one GPU buffer into a display framebuffer and returns it with
/// its line length. True only if all of them work with the compositor's line length.
pub fn self_test<T>(line_length: u32, mut import: impl FnMut() -> Option<(T, u32)>) -> bool {
    let mut held = Vec::with_capacity(SELF_TEST_BUFFERS);
    for _ in 0..SELF_TEST_BUFFERS {
        match import() {
            Some((buffer, length)) if length == line_length => held.push(buffer),
            _ => return false,
        }
    }
    true
}

/// What a client told us about a buffer, and the size of its memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferFacts {
    pub format: Format,
    pub size: (u32, u32),
    pub planes: usize,
    pub offset: u32,
    pub line_length: u32,
    /// `None` if the kernel did not say.
    pub bytes: Option<u64>,
}

/// What the display takes on this output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanoutRules {
    pub size: (u32, u32),
    /// The line length of the compositor's own buffers. The display applies a new
    /// line length at once but a new address only at the next frame, so a buffer
    /// with another line length would tear when it takes over.
    pub line_length: u32,
}

impl ScanoutRules {
    pub fn allows(&self, buffer: &BufferFacts) -> bool {
        let needed = u64::from(self.line_length) * u64::from(self.size.1);
        let most = needed.next_multiple_of(PAGE) + MAX_PADDING;
        buffer.format.modifier == Modifier::Linear
            && RGB_32BIT.contains(&buffer.format.code)
            && buffer.planes == 1
            && buffer.offset == 0
            && buffer.size == self.size
            && buffer.line_length == self.line_length
            && buffer.bytes.is_some_and(|bytes| bytes <= most)
    }
}

/// A weak handle to a buffer that was allowed on the display.
pub trait MarkedBuffer {
    fn is_gone(&self) -> bool;
    /// Take the permission back.
    fn unmark(&self);
}

/// The buffers that may go to the display, by client.
#[derive(Debug)]
pub struct Marks<C, B> {
    rules: Option<ScanoutRules>,
    ready: bool,
    buffers: Vec<(C, B)>,
}

impl<C, B> Default for Marks<C, B> {
    fn default() -> Self {
        Self {
            rules: None,
            ready: false,
            buffers: Vec::new(),
        }
    }
}

impl<C: PartialEq, B: MarkedBuffer> Marks<C, B> {
    /// Set the rules after a self-test, `None` if it failed. Buffers marked for
    /// another output size or line length lose their mark.
    pub fn set_rules(&mut self, rules: Option<ScanoutRules>) {
        self.ready = rules.is_some();
        if rules.is_some() && self.rules != rules {
            for (_, buffer) in self.buffers.drain(..) {
                buffer.unmark();
            }
            self.rules = rules;
        }
    }

    /// Decide on a new buffer of `client`. If true, `buffer` is counted until it is gone.
    pub fn admit(&mut self, client: C, facts: &BufferFacts, buffer: B) -> bool {
        self.buffers.retain(|(_, buffer)| !buffer.is_gone());
        let allowed = self.ready
            && self.rules.is_some_and(|rules| rules.allows(facts))
            && self.buffers.iter().filter(|(c, _)| *c == client).count() < MAX_MARKED_PER_CLIENT;
        if allowed {
            self.buffers.push((client, buffer));
        }
        allowed
    }
}

/// The layer of the app in front that is drawn as opaque: its lowest one, and only
/// if it covers the whole output. `layers` go from front to back.
pub fn opaque_layer(
    layers: &[Rectangle<i32, Physical>],
    output: Size<i32, Physical>,
) -> Option<usize> {
    let lowest = layers.last()?;
    lowest
        .contains_rect(Rectangle::from_size(output))
        .then(|| layers.len() - 1)
}

#[cfg(feature = "drm")]
impl MarkedBuffer for smithay::backend::allocator::dmabuf::WeakDmabuf {
    fn is_gone(&self) -> bool {
        self.is_gone()
    }

    fn unmark(&self) {
        if let Some(dmabuf) = self.upgrade() {
            dmabuf.set_node(None);
        }
    }
}

#[cfg(feature = "drm")]
impl BufferFacts {
    pub fn of(dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf) -> Self {
        use smithay::backend::allocator::Buffer;
        use smithay::reexports::rustix::fs::{seek, SeekFrom};
        Self {
            format: dmabuf.format(),
            size: (dmabuf.width(), dmabuf.height()),
            planes: dmabuf.num_planes(),
            offset: dmabuf.offsets().next().unwrap_or(0),
            line_length: dmabuf.strides().next().unwrap_or(0),
            bytes: dmabuf
                .handles()
                .next()
                .and_then(|fd| seek(fd, SeekFrom::End(0)).ok()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::{Rc, Weak};

    const RULES: ScanoutRules = ScanoutRules {
        size: (3440, 1440),
        line_length: 13760,
    };

    fn linear(code: Fourcc) -> Format {
        Format {
            code,
            modifier: Modifier::Linear,
        }
    }

    fn good() -> BufferFacts {
        BufferFacts {
            format: linear(Fourcc::Argb8888),
            size: (3440, 1440),
            planes: 1,
            offset: 0,
            line_length: 13760,
            bytes: Some(13760 * 1440),
        }
    }

    /// A buffer that knows if it is still marked.
    impl MarkedBuffer for Weak<Cell<bool>> {
        fn is_gone(&self) -> bool {
            self.strong_count() == 0
        }
        fn unmark(&self) {
            if let Some(marked) = self.upgrade() {
                marked.set(false);
            }
        }
    }

    fn admit(marks: &mut Marks<u32, Weak<Cell<bool>>>, client: u32) -> (Rc<Cell<bool>>, bool) {
        let buffer = Rc::new(Cell::new(false));
        let allowed = marks.admit(client, &good(), Rc::downgrade(&buffer));
        buffer.set(allowed);
        (buffer, allowed)
    }

    #[test]
    fn formats_are_linear_32bit_and_known_to_plane_and_renderer() {
        let tiled = Format {
            code: Fourcc::Xrgb8888,
            modifier: Modifier::from(0x0810_0000_0000_0001),
        };
        let plane: FormatSet = [
            linear(Fourcc::Xrgb8888),
            linear(Fourcc::Argb8888),
            linear(Fourcc::Bgrx8888),
            linear(Fourcc::Rgb565),
            linear(Fourcc::Yuyv),
            Format {
                code: Fourcc::Abgr8888,
                modifier: Modifier::Invalid,
            },
            tiled,
        ]
        .into_iter()
        .collect();
        let renderer: FormatSet = [
            linear(Fourcc::Argb8888),
            linear(Fourcc::Xrgb8888),
            linear(Fourcc::Abgr8888),
            linear(Fourcc::Rgb565),
            linear(Fourcc::Yuyv),
            tiled,
        ]
        .into_iter()
        .collect();
        assert_eq!(
            scanout_formats(&plane, &renderer),
            [linear(Fourcc::Xrgb8888), linear(Fourcc::Argb8888)]
        );
        assert!(scanout_formats(&FormatSet::default(), &renderer).is_empty());
    }

    #[test]
    fn self_test_needs_every_buffer_at_the_same_time() {
        for (accepted, ready) in [(0, false), (3, false), (4, true)] {
            let alive = Rc::new(());
            let mut most = 0;
            let result = self_test(13760, || {
                (Rc::strong_count(&alive) <= accepted).then(|| {
                    let held = alive.clone();
                    most = Rc::strong_count(&alive) - 1;
                    (held, 13760)
                })
            });
            assert_eq!(result, ready, "{accepted} accepted");
            assert_eq!(most, accepted, "held together");
        }
        assert!(
            !self_test(13760, || Some(((), 13824))),
            "other line length than the compositor's buffers"
        );
    }

    #[test]
    fn every_buffer_rule_refuses_alone() {
        assert!(RULES.allows(&good()));
        let page_rounded = (13760u64 * 1440).next_multiple_of(4096);
        let bad = [
            (
                "tiled",
                BufferFacts {
                    format: Format {
                        code: Fourcc::Argb8888,
                        modifier: Modifier::from(0x0810_0000_0000_0001),
                    },
                    ..good()
                },
            ),
            (
                "unknown layout",
                BufferFacts {
                    format: Format {
                        code: Fourcc::Argb8888,
                        modifier: Modifier::Invalid,
                    },
                    ..good()
                },
            ),
            (
                "not 32-bit RGB",
                BufferFacts {
                    format: linear(Fourcc::Rgb565),
                    ..good()
                },
            ),
            (
                "two planes",
                BufferFacts {
                    planes: 2,
                    ..good()
                },
            ),
            (
                "offset",
                BufferFacts {
                    offset: 4096,
                    ..good()
                },
            ),
            (
                "smaller",
                BufferFacts {
                    size: (3440, 1439),
                    ..good()
                },
            ),
            (
                "larger",
                BufferFacts {
                    size: (3441, 1440),
                    ..good()
                },
            ),
            (
                "line length",
                BufferFacts {
                    line_length: 13824,
                    ..good()
                },
            ),
            (
                "too much memory",
                BufferFacts {
                    bytes: Some(page_rounded + 64 * 1024 + 1),
                    ..good()
                },
            ),
            (
                "unknown memory",
                BufferFacts {
                    bytes: None,
                    ..good()
                },
            ),
        ];
        for (name, facts) in bad {
            assert!(!RULES.allows(&facts), "{name}");
        }
        assert!(RULES.allows(&BufferFacts {
            bytes: Some(page_rounded + 64 * 1024),
            ..good()
        }));
    }

    #[test]
    fn a_client_can_have_six_marked_buffers_alive() {
        let mut marks = Marks::default();
        marks.set_rules(Some(RULES));
        let mut held: Vec<_> = (0..6).map(|_| admit(&mut marks, 1)).collect();
        assert!(held.iter().all(|(_, allowed)| *allowed));
        assert!(!admit(&mut marks, 1).1, "seventh buffer");
        assert!(admit(&mut marks, 2).1, "another client has its own limit");
        held.pop();
        assert!(admit(&mut marks, 1).1, "a destroyed buffer frees its place");
    }

    #[test]
    fn marks_follow_the_self_test_and_the_output() {
        let mut marks = Marks::default();
        assert!(!admit(&mut marks, 1).1, "no self-test yet");
        marks.set_rules(Some(RULES));
        let (buffer, _) = admit(&mut marks, 1);
        marks.set_rules(None);
        assert!(!admit(&mut marks, 1).1, "self-test failed");
        marks.set_rules(Some(RULES));
        assert!(buffer.get(), "same output: the buffer still fits");
        marks.set_rules(Some(ScanoutRules {
            size: (1920, 1080),
            line_length: 7680,
        }));
        assert!(!buffer.get(), "a buffer of the old size may not be shown");
    }

    #[cfg(feature = "drm")]
    #[test]
    fn facts_come_from_the_dmabuf() {
        use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
        let file = tempfile::tempfile().unwrap();
        file.set_len(13760 * 1440).unwrap();
        let mut builder = Dmabuf::builder(
            (3440, 1440),
            Fourcc::Argb8888,
            Modifier::Linear,
            DmabufFlags::empty(),
        );
        assert!(builder.add_plane(file.into(), 0, 0, 13760));
        let dmabuf = builder.build().unwrap();
        assert_eq!(BufferFacts::of(&dmabuf), good());
    }

    #[test]
    fn only_a_covering_lowest_layer_is_opaque() {
        let output = Size::from((800, 600));
        let full = Rectangle::from_size(output);
        let small = Rectangle::new((0, 0).into(), (799, 600).into());
        let moved = Rectangle::new((1, 0).into(), (800, 600).into());
        assert_eq!(opaque_layer(&[full], output), Some(0));
        assert_eq!(opaque_layer(&[small], output), None);
        assert_eq!(opaque_layer(&[moved], output), None);
        assert_eq!(opaque_layer(&[full, small], output), None, "layer below");
        assert_eq!(opaque_layer(&[small, full], output), Some(1), "menu above");
        assert_eq!(opaque_layer(&[], output), None);
    }
}
