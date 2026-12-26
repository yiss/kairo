//! Lists the top-level X11 windows (for debugging headless runs).
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};

fn main() {
    let (conn, screen_num) = x11rb::rust_connection::RustConnection::connect(None).expect("connect");
    let root = conn.setup().roots[screen_num].root;
    let tree = conn.query_tree(root).unwrap().reply().unwrap();
    println!("root {root:#x} children: {}", tree.children.len());
    for &w in &tree.children {
        let geom = conn.get_geometry(w).unwrap().reply().unwrap();
        let attrs = conn.get_window_attributes(w).unwrap().reply().unwrap();
        let name = conn
            .get_property(false, w, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).to_string())
            .unwrap_or_default();
        println!(
            "win {w:#x} {}x{}+{}+{} map_state={:?} class={:?} override_redirect={} name={:?}",
            geom.width, geom.height, geom.x, geom.y, attrs.map_state, attrs.class, attrs.override_redirect, name
        );
    }
}
