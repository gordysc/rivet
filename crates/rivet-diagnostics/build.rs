//! Generate the capture vocabulary from the same declarations that define the protocol.

use std::{collections::BTreeSet, env, fs, path::Path};
use syn::{Item, LitStr, Token, parse::ParseStream};

/// Read only literal method names. The macro checks scopes and outputs in core.
fn scan(dir: &Path, methods: &mut BTreeSet<String>, tags: &mut BTreeSet<String>) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            scan(&path, methods, tags)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            for item in syn::parse_file(&fs::read_to_string(&path)?)?.items {
                match item {
                    Item::Macro(m) if m.mac.path.segments.last().is_some_and(|s| s.ident == "method") => {
                        methods.insert(m.mac.parse_body_with(|input: ParseStream<'_>| {
                            input.parse::<syn::Type>()?;
                            input.parse::<Token![,]>()?;
                            let name = input.parse::<LitStr>()?.value();
                            input.parse::<proc_macro2::TokenStream>()?;
                            Ok(name)
                        })?);
                    }
                    Item::Enum(e)
                        if path.ends_with("event.rs")
                            && matches!(e.ident.to_string().as_str(), "Event" | "Signal" | "ClientFrame" | "ServerFrame") =>
                    {
                        // Serde inserts an underscore before each capital after the first.
                        for variant in e.variants {
                            if variant.ident == "Unknown" {
                                continue;
                            }
                            let mut tag = String::new();
                            for ch in variant.ident.to_string().chars() {
                                if ch.is_uppercase() && !tag.is_empty() {
                                    tag.push('_');
                                }
                                tag.push(ch.to_ascii_lowercase());
                            }
                            tags.insert(tag);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// Cargo reruns this check when a protocol source is added, removed or edited.
fn main() -> anyhow::Result<()> {
    let core = Path::new("../rivet-core/src");
    println!("cargo:rerun-if-changed={}", core.display());
    let (mut methods, mut tags) = (BTreeSet::new(), BTreeSet::new());
    scan(core, &mut methods, &mut tags)?;
    let mut output = String::new();
    for (name, set) in [("METHODS", methods), ("TAGS", tags)] {
        anyhow::ensure!(!set.is_empty(), "Cannot find protocol names. Check the core declarations.");
        output.push_str(&format!(
            "/// Static protocol labels from core.\npub const {name}: &[&str] = &{:?};\n",
            set.into_iter().collect::<Vec<_>>()
        ));
    }
    fs::write(Path::new(&env::var("OUT_DIR")?).join("protocol.rs"), output)?;
    Ok(())
}
