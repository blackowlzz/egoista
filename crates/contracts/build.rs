use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-changed=schema/contracts.json");
    let raw = fs::read_to_string("schema/contracts.json").expect("schema/contracts.json");
    let schema: schemars::schema::RootSchema = serde_json::from_str(&raw).expect("parse schema");
    let mut ts = typify::TypeSpace::new(typify::TypeSpaceSettings::default().with_derive("PartialEq".into()));
    ts.add_root_schema(schema).expect("typify");
    let file = syn::parse2::<syn::File>(ts.to_stream()).expect("syn");
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("contracts.rs");
    fs::write(out, prettyplease::unparse(&file)).unwrap();
}
