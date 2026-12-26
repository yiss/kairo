//! Minimal X11 screenshot helper used to capture the GPUI app under Xvfb.
//!
//! Usage: x11shot <out.png> [x y w h]

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
use x11rb::rust_connection::RustConnection;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out = args.get(1).cloned().unwrap_or_else(|| "shot.png".to_string());
    let (conn, screen_num) = RustConnection::connect(None).expect("connect to X display (set DISPLAY)");
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let geom = conn.get_geometry(root).expect("geometry").reply().expect("geometry reply");
    let (sw, sh) = (geom.width, geom.height);
    let image = conn
        .get_image(ImageFormat::Z_PIXMAP, root, 0, 0, sw, sh, !0)
        .expect("get_image")
        .reply()
        .expect("get_image reply");
    let data = image.data;
    assert_eq!(data.len(), (sw as usize) * (sh as usize) * 4, "expected 32-bit ZPixmap");
    let mut rgba = vec![0u8; (sw as usize) * (sh as usize) * 4];
    for (i, px) in data.chunks_exact(4).enumerate() {
        // Little-endian BGRX.
        rgba[i * 4] = px[2];
        rgba[i * 4 + 1] = px[1];
        rgba[i * 4 + 2] = px[0];
        rgba[i * 4 + 3] = 255;
    }
    let full = image::RgbaImage::from_raw(sw as u32, sh as u32, rgba).expect("image buffer");
    let img = if args.len() >= 6 {
        let x: u32 = args[2].parse().unwrap();
        let y: u32 = args[3].parse().unwrap();
        let w: u32 = args[4].parse().unwrap();
        let h: u32 = args[5].parse().unwrap();
        image::imageops::crop_imm(&full, x, y, w, h).to_image()
    } else {
        full
    };
    img.save(&out).expect("save png");
    println!("wrote {out} ({}x{})", img.width(), img.height());
}
