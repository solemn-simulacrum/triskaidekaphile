//! Nix's on-disk formats, as pure functions over bytes.

pub mod drv;
pub mod path;
pub mod shape;

use std::collections::{BTreeMap, BTreeSet};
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
    Ok(load_more(roots, &BTreeMap::new())?.into_iter().collect())
}

/// What of the closure of `roots` is not in `known`, read from the local
/// store's files, each input before the derivations that use it, with its
/// shape. An evaluator that hands derivations over as it makes them
/// (`crate::stream`) has mostly handed over the inputs already, so this is
/// usually the one file.
pub fn load_more(
    roots: &[DrvPath],
    known: &BTreeMap<DrvPath, Derivation>,
) -> Result<Vec<(DrvPath, Derivation)>, LoadError> {
    let mut read = BTreeMap::new();
    let mut todo: Vec<DrvPath> = roots.to_vec();
    while let Some(p) = todo.pop() {
        if read.contains_key(&p) || known.contains_key(&p) {
            continue;
        }
        let text = fs::read(p.to_string()).map_err(|e| LoadError::Io(p.clone(), e))?;
        let d = Derivation::parse(&p, &text).map_err(|e| LoadError::Drv(p.clone(), e))?;
        todo.extend(
            d.input_drvs
                .keys()
                .filter(|q| !read.contains_key(*q) && !known.contains_key(*q))
                .cloned(),
        );
        read.insert(p, d);
    }
    Ok(shaped(read, known))
}

/// `new`, inputs first, each with its shape. An input is in `new` or in
/// `known`; its kind, which the shape counts, is its pname, or one kind for
/// every fixed-output input: two unpack builds of different crate tarballs
/// are one shape.
pub fn shaped(
    mut new: BTreeMap<DrvPath, Derivation>,
    known: &BTreeMap<DrvPath, Derivation>,
) -> Vec<(DrvPath, Derivation)> {
    let kind = |d: &Derivation| {
        if d.is_fixed_output() {
            "<fod>".to_string()
        } else {
            d.pname.clone()
        }
    };
    let kinds: BTreeMap<DrvPath, String> = new.iter().map(|(p, d)| (p.clone(), kind(d))).collect();
    // depth first, each derivation after its inputs
    let mut order: Vec<DrvPath> = Vec::with_capacity(new.len());
    let mut placed: BTreeSet<&DrvPath> = BTreeSet::new();
    for start in new.keys() {
        let mut stack = vec![(start, false)];
        while let Some((p, inputs_placed)) = stack.pop() {
            if placed.contains(p) {
                continue;
            }
            if inputs_placed {
                placed.insert(p);
                order.push(p.clone());
                continue;
            }
            stack.push((p, true));
            for i in new[p].input_drvs.keys() {
                if let Some((i, _)) = new.get_key_value(i)
                    && !placed.contains(i)
                {
                    stack.push((i, false));
                }
            }
        }
    }
    drop(placed);
    order
        .into_iter()
        .map(|p| {
            let mut d = new.remove(&p).expect("ordered from these");
            let inputs: Vec<String> = d
                .input_drvs
                .keys()
                .map(|i| {
                    kinds
                        .get(i)
                        .cloned()
                        .or_else(|| known.get(i).map(kind))
                        .expect("an input is new or known")
                })
                .collect();
            d.shape = shape::with_inputs(d.own_shape, inputs.iter().map(String::as_str).collect());
            (p, d)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::tests::Graph;

    #[test]
    fn inputs_come_first_and_shapes_match_whatever_was_known() {
        let mut g = Graph::default();
        let src = g.add("src.tar.gz", true, &[]);
        let cc = g.add("cc", false, &[]);
        let lib = g.add("lib", false, &[&src, &cc]);
        let app = g.add("app", false, &[&lib, &cc]);
        let all = shaped(g.drvs.clone(), &BTreeMap::new());
        let pos = |d: &DrvPath| all.iter().position(|(p, _)| p == d).unwrap();
        assert!(pos(&src) < pos(&lib) && pos(&cc) < pos(&lib) && pos(&lib) < pos(&app));

        // the same derivations in two pieces get the same shapes
        let (first, second): (BTreeMap<_, _>, BTreeMap<_, _>) = g
            .drvs
            .clone()
            .into_iter()
            .partition(|(p, _)| *p == src || *p == cc);
        let known: BTreeMap<_, _> = shaped(first, &BTreeMap::new()).into_iter().collect();
        let rest = shaped(second, &known);
        for (p, d) in known.iter().chain(rest.iter().map(|(p, d)| (p, d))) {
            assert_eq!(d.shape, all[pos(p)].1.shape, "{p}");
        }
    }
}
