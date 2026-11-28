fn main() {
    let query = std::env::args().nth(1).unwrap_or_else(|| "File".to_string());
    if query.starts_with("dumpin:") {
        use sys_mcp::gui::backend::local::LocalBackend;
        use sys_mcp::gui::types::AccessibilityQuery;
        use sys_mcp::gui::GuiClient;
        let t0 = std::time::Instant::now();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let c = GuiClient::new(LocalBackend::new(false).unwrap());
            let hint = &query[7..];
            let w = c.list_windows().await.unwrap().into_iter().find(|w| w.title.to_ascii_lowercase().contains(&hint.to_ascii_lowercase())).unwrap();
            let nodes = c.find_ui_elements(AccessibilityQuery { name: None, role: None, window_id: Some(w.id), max_depth: Some(14) }).await.unwrap();
            for n in nodes.iter().take(25) { println!("{:?} | {:?} | cx={:?} cy={:?} | actions={:?}", n.role, n.name, n.cx, n.cy, n.actions); }
            println!("total {} in {:.3}s", nodes.len(), t0.elapsed().as_secs_f64());
        });
        return;
    }
    if query.starts_with("in:") {
        let parts: Vec<&str> = query[3..].split('|').collect();
        if parts.len() == 2 {
            let t0 = std::time::Instant::now();
            match igris_vendor::uia_click_in(parts[0], parts[1]) {
                Ok(msg) => println!("OK ({:.3}s): {msg}", t0.elapsed().as_secs_f64()),
                Err(e) => println!("ERR ({:.3}s): {e}", t0.elapsed().as_secs_f64()),
            }
            return;
        }
    }
    if query == "dump" {
        use sys_mcp::gui::backend::local::LocalBackend;
        use sys_mcp::gui::types::AccessibilityQuery;
        use sys_mcp::gui::GuiClient;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let c = GuiClient::new(LocalBackend::new(false).unwrap());
            let nodes = c.find_ui_elements(AccessibilityQuery { name: None, role: None, window_id: None, max_depth: Some(6) }).await.unwrap();
            for n in nodes.iter().take(25) {
                println!("{:?} | {:?} | cx={:?} cy={:?} | actions={:?}", n.role, n.name, n.cx, n.cy, n.actions);
            }
            println!("total {}", nodes.len());
        });
        return;
    }
    let t0 = std::time::Instant::now();
    match igris_vendor::uia_click(&query) {
        Ok(msg) => println!("OK ({:.3}s): {msg}", t0.elapsed().as_secs_f64()),
        Err(e) => println!("ERR ({:.3}s): {e}", t0.elapsed().as_secs_f64()),
    }
}
