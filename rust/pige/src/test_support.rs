//! Helpers shared by the unit tests.

/// A headless wgpu renderer for layout tests. The tests that use it are
/// `#[ignore]`d by default because they need a GPU adapter.
pub(crate) fn headless_renderer() -> iced::Renderer {
    use iced::advanced::renderer::Headless;
    futures::executor::block_on(<iced::Renderer as Headless>::new(
        iced::Font::DEFAULT,
        16.0.into(),
        None,
    ))
    .expect("headless wgpu adapter")
}
