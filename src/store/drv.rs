//! The ATerm derivation format (derivations.cc:parseDerivation), read only.
//!
//! Only what scheduling needs is kept: outputs, inputs, platform and a few
//! env attributes. Content-addressed floating, impure and dynamic
//! derivations are refused at parse time, so the rest of the crate can assume
//! every output path is known before anything builds.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::path::{DrvPath, OutputName, PathError, StorePath, pname_of};
use super::shape::{self, Role, Shape};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrvError {
    Syntax {
        at: usize,
        why: &'static str,
    },
    Path(PathError),
    /// A valid derivation this prototype does not schedule.
    Unsupported(String),
}

impl fmt::Display for DrvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DrvError::Syntax { at, why } => write!(f, "bad derivation at byte {at}: {why}"),
            DrvError::Path(e) => e.fmt(f),
            DrvError::Unsupported(why) => write!(f, "unsupported derivation: {why}"),
        }
    }
}

impl std::error::Error for DrvError {}

impl From<PathError> for DrvError {
    fn from(e: PathError) -> Self {
        DrvError::Path(e)
    }
}

/// What a derivation produces. A fixed-output derivation has exactly one
/// output named `out` and its path follows from the declared hash; an
/// input-addressed one names every output path in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outputs {
    InputAddressed(BTreeMap<OutputName, StorePath>),
    Fixed { out: StorePath },
}

impl Outputs {
    pub fn path(&self, name: &OutputName) -> Option<&StorePath> {
        match self {
            Outputs::InputAddressed(m) => m.get(name),
            Outputs::Fixed { out } => (name.as_str() == "out").then_some(out),
        }
    }

    pub fn names(&self) -> BTreeSet<OutputName> {
        match self {
            Outputs::InputAddressed(m) => m.keys().cloned().collect(),
            Outputs::Fixed { .. } => BTreeSet::from([OutputName::out()]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Derivation {
    pub name: String,
    pub outputs: Outputs,
    pub input_drvs: BTreeMap<DrvPath, BTreeSet<OutputName>>,
    pub input_srcs: BTreeSet<StorePath>,
    pub system: String,
    /// `pname`, or the name without its version.
    pub pname: String,
    /// What it is to its package, if not the package itself
    /// (`shape::Role`).
    pub role: Option<Role>,
    /// `enableParallelBuilding`: the cold-start guess of whether a build uses
    /// more than one core.
    pub parallel: bool,
    /// `preferLocalBuild`: a cold-start hint that the build is tiny.
    pub prefer_local: bool,
    /// `allowSubstitutes`, true unless set false: Nix never substitutes the
    /// outputs of one that says false (`writeText`, `runCommandLocal`), so
    /// a cache need not be asked about them (`crate::stream`).
    pub allow_substitutes: bool,
    pub required_features: BTreeSet<String>,
    /// What the derivation is with its identity blanked out. Set from the
    /// derivation alone at parse time; `crate::store::load_closure` folds in
    /// the kinds of its inputs once those are read.
    pub shape: Shape,
    pub(crate) own_shape: u64,
}

impl Derivation {
    pub fn is_fixed_output(&self) -> bool {
        matches!(self.outputs, Outputs::Fixed { .. })
    }

    pub fn parse(drv: &DrvPath, text: &[u8]) -> Result<Derivation, DrvError> {
        let mut p = Parser { s: text, i: 0 };
        if text.starts_with(b"DrvWithVersion(") {
            return Err(DrvError::Unsupported(format!(
                "{drv} uses a versioned ATerm (dynamic derivations)"
            )));
        }
        p.lit(b"Derive(")?;

        let mut raw_outputs = Vec::new();
        p.list(|p| {
            p.lit(b"(")?;
            let name = p.string()?;
            p.lit(b",")?;
            let path = p.string()?;
            p.lit(b",")?;
            let algo = p.string()?;
            p.lit(b",")?;
            let hash = p.string()?;
            p.lit(b")")?;
            raw_outputs.push((name, path, algo, hash));
            Ok(())
        })?;
        p.lit(b",")?;

        let mut input_drvs = BTreeMap::new();
        p.list(|p| {
            p.lit(b"(")?;
            let path = DrvPath::parse(&p.string()?)?;
            p.lit(b",")?;
            let mut outs = BTreeSet::new();
            p.list(|p| {
                outs.insert(OutputName::new(&p.string()?)?);
                Ok(())
            })?;
            p.lit(b")")?;
            input_drvs.insert(path, outs);
            Ok(())
        })?;
        p.lit(b",")?;

        let mut input_srcs = BTreeSet::new();
        p.list(|p| {
            input_srcs.insert(StorePath::parse(&p.string()?)?);
            Ok(())
        })?;
        p.lit(b",")?;
        let system = p.string()?;
        p.lit(b",")?;
        let builder = p.string()?;
        p.lit(b",")?;
        let mut args = Vec::new();
        p.list(|p| {
            args.push(p.string()?);
            Ok(())
        })?;
        p.lit(b",")?;
        let mut env = BTreeMap::new();
        p.list(|p| {
            p.lit(b"(")?;
            let k = p.string()?;
            p.lit(b",")?;
            let v = p.string()?;
            p.lit(b")")?;
            env.insert(k, v);
            Ok(())
        })?;
        p.lit(b")")?;
        if p.i != text.len() {
            return Err(p.err("trailing bytes"));
        }

        let outputs = classify_outputs(drv, raw_outputs)?;
        let name = drv.name().to_string();
        let attrs = Attrs::of(&env);
        let given_version = attrs.string("version");
        let pname = attrs
            .string("pname")
            .unwrap_or_else(|| pname_of(&name).to_string());
        let role = Role::of(&name, &pname, given_version.as_deref());
        let version = given_version.or_else(|| name.get(pname.len() + 1..).map(str::to_string));
        let own_shape = shape::own(
            &name,
            &pname,
            version.as_deref(),
            &builder,
            &args,
            &attrs.flat(&env),
        );
        Ok(Derivation {
            pname,
            role,
            shape: shape::with_inputs(own_shape, Vec::new()),
            own_shape,
            parallel: attrs.flag("enableParallelBuilding") == Some(true),
            prefer_local: attrs.flag("preferLocalBuild") == Some(true),
            allow_substitutes: attrs.flag("allowSubstitutes") != Some(false),
            required_features: attrs
                .words("requiredSystemFeatures")
                .unwrap_or_default()
                .into_iter()
                .collect(),
            name,
            outputs,
            input_drvs,
            input_srcs,
            system,
        })
    }
}

/// Where a derivation keeps its attributes. Without structured attrs they
/// are its environment, where true is "1", false "" and a list is words
/// split by spaces. With `__structuredAttrs` (most of nixpkgs' stdenv now)
/// the environment has only `__json` and the output paths, and the
/// attributes are a JSON object in `__json`, with real booleans and lists.
/// Read only from the environment, such a derivation looks like one that
/// sets nothing: a parallel build is charged as serial, and a `kvm` build
/// may be placed where there is no kvm.
enum Attrs<'a> {
    Env(&'a BTreeMap<String, String>),
    Json(serde_json::Map<String, serde_json::Value>),
}

impl<'a> Attrs<'a> {
    fn of(env: &'a BTreeMap<String, String>) -> Attrs<'a> {
        match env.get("__json").map(|j| serde_json::from_str(j)) {
            Some(Ok(serde_json::Value::Object(o))) => Attrs::Json(o),
            _ => Attrs::Env(env),
        }
    }

    fn string(&self, k: &str) -> Option<String> {
        match self {
            Attrs::Env(env) => env.get(k).cloned(),
            Attrs::Json(o) => o.get(k)?.as_str().map(str::to_string),
        }
    }

    fn flag(&self, k: &str) -> Option<bool> {
        match self {
            Attrs::Env(env) => env.get(k).map(|v| v == "1"),
            Attrs::Json(o) => o.get(k)?.as_bool(),
        }
    }

    fn words(&self, k: &str) -> Option<Vec<String>> {
        match self {
            Attrs::Env(env) => Some(env.get(k)?.split_whitespace().map(str::to_string).collect()),
            Attrs::Json(o) => Some(
                o.get(k)?
                    .as_array()?
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
            ),
        }
    }

    /// The attributes as one key-to-text map for the shape, so a structured
    /// derivation is hashed key by key as an unstructured one is, and the
    /// keys the shape leaves out (name, version, a bench's salt) are left
    /// out of it too, not hashed inside `__json`.
    fn flat(&self, env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        match self {
            Attrs::Env(env) => (*env).clone(),
            Attrs::Json(o) => env
                .iter()
                .filter(|(k, _)| k.as_str() != "__json")
                .map(|(k, v)| (k.clone(), v.clone()))
                .chain(o.iter().map(|(k, v)| {
                    let text = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    (k.clone(), text)
                }))
                .collect(),
        }
    }
}

fn classify_outputs(
    drv: &DrvPath,
    raw: Vec<(String, String, String, String)>,
) -> Result<Outputs, DrvError> {
    let fixed = raw.iter().any(|(_, _, _, hash)| !hash.is_empty());
    if fixed {
        let [(name, path, _, _)] = raw.as_slice() else {
            return Err(DrvError::Unsupported(format!(
                "{drv} is fixed-output with more than one output"
            )));
        };
        if name != "out" {
            return Err(DrvError::Unsupported(format!(
                "{drv} is fixed-output with an output named '{name}'"
            )));
        }
        return Ok(Outputs::Fixed {
            out: StorePath::parse(path)?,
        });
    }
    let mut m = BTreeMap::new();
    for (name, path, algo, _) in raw {
        if path.is_empty() {
            let kind = if algo.is_empty() {
                "deferred or impure"
            } else {
                "content-addressed"
            };
            return Err(DrvError::Unsupported(format!(
                "{drv} has a {kind} output '{name}', whose path is not known before the build"
            )));
        }
        m.insert(OutputName::new(&name)?, StorePath::parse(&path)?);
    }
    Ok(Outputs::InputAddressed(m))
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn err(&self, why: &'static str) -> DrvError {
        DrvError::Syntax { at: self.i, why }
    }

    fn lit(&mut self, l: &[u8]) -> Result<(), DrvError> {
        if self.s[self.i..].starts_with(l) {
            self.i += l.len();
            Ok(())
        } else {
            Err(self.err("unexpected token"))
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    /// `[a,b,c]`, with `item` reading one element.
    fn list(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<(), DrvError>,
    ) -> Result<(), DrvError> {
        self.lit(b"[")?;
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(());
        }
        loop {
            item(self)?;
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return Err(self.err("expected ',' or ']'")),
            }
        }
    }

    /// A quoted string with the escapes of derivations.cc:printString.
    fn string(&mut self) -> Result<String, DrvError> {
        self.lit(b"\"")?;
        let mut out = Vec::new();
        loop {
            let c = self.peek().ok_or_else(|| self.err("unterminated string"))?;
            self.i += 1;
            match c {
                b'"' => break,
                b'\\' => {
                    let e = self.peek().ok_or_else(|| self.err("unterminated escape"))?;
                    self.i += 1;
                    out.push(match e {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        other => other,
                    });
                }
                c => out.push(c),
            }
        }
        // env values may be any bytes; only keys and paths need to be text,
        // and those are checked where they are parsed
        Ok(String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drv_path(name: &str) -> DrvPath {
        DrvPath::parse(&format!(
            "/nix/store/hjhpvczn6syp7ak8fp7imhdz9drgxviw-{name}.drv"
        ))
        .unwrap()
    }

    const IA: &str = r#"Derive([("dev","/nix/store/1b0n63amyzy9c0lha7qvkn8lshdf4p3k-x-1.0-dev","",""),("out","/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-x-1.0","","")],[("/nix/store/4b0n63amyzy9c0lha7qvkn8lshdf4p3k-bash-5.2.drv",["out"]),("/nix/store/5b0n63amyzy9c0lha7qvkn8lshdf4p3k-gcc-14.drv",["lib","out"])],["/nix/store/6b0n63amyzy9c0lha7qvkn8lshdf4p3k-builder.sh"],"x86_64-linux","/nix/store/7b0n63amyzy9c0lha7qvkn8lshdf4p3k-bash/bin/bash",["-e","/x"],[("enableParallelBuilding","1"),("name","x-1.0"),("script","echo \"hi\"\nexit 0")])"#;

    #[test]
    fn reads_an_input_addressed_derivation() {
        let d = Derivation::parse(&drv_path("x-1.0"), IA.as_bytes()).unwrap();
        assert_eq!(d.pname, "x");
        assert!(d.parallel);
        assert!(!d.is_fixed_output());
        assert_eq!(d.outputs.names().len(), 2);
        assert_eq!(d.input_drvs.len(), 2);
        let gcc = d.input_drvs.values().nth(1).unwrap();
        assert_eq!(gcc.len(), 2);
        assert_eq!(d.system, "x86_64-linux");
    }

    /// `__structuredAttrs = true` (most of nixpkgs' stdenv builds now):
    /// every attribute is in one JSON object under `__json`, with real
    /// booleans and lists. The env holds only that and the output paths.
    fn structured(attrs: &str, name: &str) -> String {
        let json = attrs.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            r#"Derive([("out","/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-{name}","","")],[],[],"x86_64-linux","/bin/sh",[],[("__json","{json}"),("out","/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-{name}")])"#
        )
    }

    #[test]
    fn reads_attributes_from_structured_attrs() {
        let text = structured(
            r#"{"name":"jq-1.8.2","pname":"jq","version":"1.8.2","enableParallelBuilding":true,"preferLocalBuild":true,"allowSubstitutes":false,"requiredSystemFeatures":["kvm","big-parallel"]}"#,
            "jq-1.8.2",
        );
        let d = Derivation::parse(&drv_path("jq-1.8.2"), text.as_bytes()).unwrap();
        assert_eq!(d.pname, "jq");
        assert!(d.parallel, "enableParallelBuilding is a JSON true");
        assert!(d.prefer_local);
        assert!(!d.allow_substitutes);
        assert_eq!(
            d.required_features,
            ["big-parallel", "kvm"].map(String::from).into()
        );
    }

    #[test]
    fn structured_attrs_left_unset_are_unset() {
        let text = structured(r#"{"name":"jq-1.8.2","pname":"jq"}"#, "jq-1.8.2");
        let d = Derivation::parse(&drv_path("jq-1.8.2"), text.as_bytes()).unwrap();
        assert!(!d.parallel && !d.prefer_local && d.allow_substitutes);
        assert!(d.required_features.is_empty());
    }

    #[test]
    fn a_bench_salt_inside_structured_attrs_is_not_part_of_the_shape() {
        let salted = |salt: &str| {
            let text = structured(
                &format!(
                    r#"{{"name":"jq-1.8.2","pname":"jq","version":"1.8.2","buildPhase":"make","TRISKAIDEKAPHILE_SALT":"{salt}"}}"#
                ),
                "jq-1.8.2",
            );
            Derivation::parse(&drv_path("jq-1.8.2"), text.as_bytes())
                .unwrap()
                .own_shape
        };
        assert_eq!(salted("r1-tk"), salted("r2-nix"));
    }

    #[test]
    fn reads_a_fixed_output_derivation() {
        let fod = r#"Derive([("out","/nix/store/3b0n63amyzy9c0lha7qvkn8lshdf4p3k-src.tar.gz","sha256","abcd")],[],[],"x86_64-linux","builtin:fetchurl",[],[("pname","src")])"#;
        let d = Derivation::parse(&drv_path("src.tar.gz"), fod.as_bytes()).unwrap();
        assert!(d.is_fixed_output());
        assert!(d.outputs.path(&OutputName::out()).is_some());
    }

    #[test]
    fn refuses_floating_ca() {
        let ca = r#"Derive([("out","","r:sha256","")],[],[],"x86_64-linux","/bin/sh",[],[])"#;
        let e = Derivation::parse(&drv_path("ca"), ca.as_bytes()).unwrap_err();
        assert!(matches!(e, DrvError::Unsupported(_)), "{e}");
    }

    #[test]
    fn refuses_garbage() {
        assert!(Derivation::parse(&drv_path("x"), b"Derive([").is_err());
        let mut t = IA.to_string();
        t.push('x');
        assert!(Derivation::parse(&drv_path("x"), t.as_bytes()).is_err());
    }
}
