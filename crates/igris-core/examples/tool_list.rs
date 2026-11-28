fn main() {
    let mut names: Vec<String> = igris_core::tools::registry()
        .specs()
        .into_iter()
        .map(|s| s.name)
        .collect();
    names.sort();
    println!("{}", names.join("\n"));
}
