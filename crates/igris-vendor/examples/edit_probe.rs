use std::fs;

fn main() {
    let dir = std::env::temp_dir().join("igris-vendor-edit-probe");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("note.txt");
    fs::write(&file, "hello old world\nsecond line\n").unwrap();

    let edits = vec![("old".to_string(), "new".to_string())];

    match igris_vendor::edit_file(&dir, file.to_str().unwrap(), &edits, true) {
        Ok(diff) => println!("DRY RUN OK:\n{diff}"),
        Err(e) => println!("DRY RUN ERR: {e}"),
    }
    println!("after dry run: {:?}", fs::read_to_string(&file).unwrap());

    match igris_vendor::edit_file(&dir, file.to_str().unwrap(), &edits, false) {
        Ok(diff) => println!("APPLY OK:\n{diff}"),
        Err(e) => println!("APPLY ERR: {e}"),
    }
    println!("after apply: {:?}", fs::read_to_string(&file).unwrap());
}
