use slint::platform::software_renderer::{
    MinimalSoftwareWindow, RenderingRotation, RepaintBufferType, Rgb565Pixel,
};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::ComponentHandle;
use std::rc::Rc;

slint::include_modules!();

struct Display(Rc<MinimalSoftwareWindow>);

impl Platform for Display {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

// 首帧直接渲染到内存，后续由 DRM 提供同格式缓冲区。
fn render_frame() -> Result<Vec<Rgb565Pixel>, Box<dyn std::error::Error>> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Display(window.clone())))?;
    let ui = MainWindow::new()?;
    window.set_size(slint::PhysicalSize::new(320, 480));
    ui.show()?;
    let mut frame = vec![Rgb565Pixel(0); 320 * 480];
    window.draw_if_needed(|renderer| {
        renderer.set_rendering_rotation(RenderingRotation::Rotate180);
        renderer.render(&mut frame, 320);
    });
    Ok(frame)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let frame = render_frame()?;
    println!("mu5250-ui: {} RGB565 pixels (offscreen)", frame.len());
    Ok(())
}

#[test]
fn software_renderer_draws_rgb565_frame() {
    let frame = render_frame().unwrap();
    assert_eq!(frame.len(), 320 * 480);
    assert!(frame.iter().any(|pixel| pixel.0 != frame[0].0));
}
