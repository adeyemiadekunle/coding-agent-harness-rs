//! Checks what the documentation of the library promises: a new field or variant does not break
//! programs that use its types.

use std::path::{Path, PathBuf};

/// Types that stay as they are, or that a program builds with `..Type::new(...)`.
const CLOSED: [&str; 6] = [
    "Role",
    "Message",
    "CompletionRequest",
    "CompletionResponse",
    "HookConfig",
    "ToolContext",
];

struct Found {
    /// All files of the documented modules.
    source: String,
    types: Vec<Type>,
}

struct Type {
    name: String,
    is_enum: bool,
    attributes: String,
    body: String,
}

/// Reads a module and the documented ones in it.
fn read(file: &Path, found: &mut Found) {
    let text = std::fs::read_to_string(file).unwrap();
    let dir = match file.file_stem().unwrap().to_str().unwrap() {
        "lib" | "mod" => file.parent().unwrap().to_path_buf(),
        name => file.with_file_name(name),
    };
    let mut attributes = String::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if line.starts_with("#[") || line.starts_with("///") {
            attributes += line;
            continue;
        }
        let attributes = std::mem::take(&mut attributes);
        if attributes.contains("doc(hidden)") {
            continue;
        }
        if let Some(name) = line.strip_prefix("pub mod ") {
            let name = name.trim_end_matches(';');
            let places: [PathBuf; 2] = [
                dir.join(format!("{name}.rs")),
                dir.join(name).join("mod.rs"),
            ];
            if let Some(place) = places.iter().find(|place| place.is_file()) {
                read(place, found);
            }
            continue;
        }
        let is_enum = line.starts_with("pub enum ");
        let start = ["pub enum ", "pub struct "];
        let Some(rest) = start.iter().find_map(|s| line.strip_prefix(s)) else {
            continue;
        };
        if !line.ends_with('{') {
            continue;
        }
        let body: Vec<&str> = lines.by_ref().take_while(|line| *line != "}").collect();
        let is_name = |c: char| c.is_alphanumeric() || c == '_';
        found.types.push(Type {
            name: rest.split(|c| !is_name(c)).next().unwrap().into(),
            is_enum,
            attributes,
            body: body.join("\n"),
        });
    }
    found.source += &text;
}

#[test]
fn public_types_have_room_for_more() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut broken = Vec::new();
    let mut count = 0;
    for lib in [
        "src/lib.rs",
        "crates/kestrel-core/src/lib.rs",
        "crates/kestrel-sdk/src/lib.rs",
    ] {
        let mut found = Found {
            source: String::new(),
            types: Vec::new(),
        };
        read(&root.join(lib), &mut found);
        count += found.types.len();
        for ty in &found.types {
            // A struct with a private field cannot be built elsewhere.
            let fields = ty.body.lines().map(str::trim);
            let mut fields = fields.filter(|l| !l.is_empty() && !l.starts_with(['/', '#']));
            let is_open = ty.is_enum || fields.all(|field| field.starts_with("pub "));
            let is_ready = ty.attributes.contains("non_exhaustive")
                || !ty.is_enum
                    && (ty.attributes.contains("Default")
                        || found
                            .source
                            .contains(&format!("impl Default for {} ", ty.name)));
            if is_open && !is_ready && !CLOSED.contains(&ty.name.as_str()) {
                broken.push(ty.name.clone());
            }
        }
    }
    assert!(count > 80, "only {count} types were found");
    assert!(
        broken.is_empty(),
        "these need `#[non_exhaustive]` or `Default`: {broken:?}"
    );
}
