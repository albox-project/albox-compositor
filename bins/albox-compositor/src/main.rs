#[cfg(feature = "host")]
mod backend;

fn main() {
    #[cfg(feature = "host")]
    backend::winit::run();
}
