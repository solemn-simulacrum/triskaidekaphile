//! Nix's on-disk formats, as pure functions over bytes.

pub mod drv;
pub mod path;
pub mod shape;

use std::collections::BTreeMap;
use std::{fs, io};

use drv::{Derivation, DrvError};
use path::DrvPath;

#[derive(Debug)]
pub enum LoadError {
    Io(DrvPath, io::Error),
    Drv(DrvPath, DrvError),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Io(p, e) => write!(f, "cannot read {p}: {e}"),
            LoadError::Drv(p, e) => write!(f, "{p}: {e}"),
        }
    }
}

impl std::error::Error for LoadError {}

/// Every derivation reachable from `roots`, read from the local store's
/// files. The `.drv` files are where `nix-instantiate` left them; the
/// executors that build them are a separate question (`crate::plan`).
pub fn load_closure(roots: &[DrvPath]) -> Result<BTreeMap<DrvPath, Derivation>, LoadError> {
    let mut seen = BTreeMap::new();
    let mut todo: Vec<DrvPath> = roots.to_vec();
    while let Some(p) = todo.pop() {
        if seen.contains_key(&p) {
            continue;
        }
        let text = fs::read(p.to_string()).map_err(|e| LoadError::Io(p.clone(), e))?;
        let d = Derivation::parse(&p, &text).map_err(|e| LoadError::Drv(p.clone(), e))?;
        todo.extend(
            d.input_drvs
                .keys()
                .filter(|q| !seen.contains_key(*q))
                .cloned(),
        );
        seen.insert(p, d);
    }
    // an input's kind is its pname, or one kind for every fixed-output
    // input: two unpack builds of different crate tarballs are one shape
    let kinds: BTreeMap<DrvPath, String> = seen
        .iter()
        .map(|(p, d)| {
            let k = if d.is_fixed_output() {
                "<fod>".to_string()
            } else {
                d.pname.clone()
            };
            (p.clone(), k)
        })
        .collect();
    for d in seen.values_mut() {
        let inputs = d.input_drvs.keys().map(|i| kinds[i].as_str()).collect();
        d.shape = shape::with_inputs(d.own_shape, inputs);
    }
    Ok(seen)
}
