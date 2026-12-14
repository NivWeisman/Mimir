//! Content hash of the compilation inputs a sidecar request carries.
//!
//! Two caches key on "has anything slang would see changed?": the server's
//! skip-if-unchanged elaborate check and the client's `expandMacro`
//! payload negotiation. They used to hash the request fields separately and
//! drifted — the elaborate hash ignored `single_unit` and `timescale`, so a
//! config change touching only those could be mistaken for "nothing
//! changed". Both now go through [`compilation_inputs_hash`].

use std::hash::{Hash, Hasher};

use crate::protocol::{ElaborateParams, ExpandMacroParams, MacroDefine, SourceFile};

/// The request fields that determine what slang compiles — every field
/// shared by [`ElaborateParams`] and [`ExpandMacroParams`], borrowed.
struct CompilationInputs<'a> {
    files: &'a [SourceFile],
    include_dirs: &'a [String],
    defines: &'a [MacroDefine],
    extra_args: &'a [String],
    single_unit: bool,
    timescale: Option<&'a str>,
    top: Option<&'a str>,
}

impl CompilationInputs<'_> {
    fn hash(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // `Hash` for slices and `str` is length-/terminator-delimited, so
        // adjacent fields can't run into each other.
        for f in self.files {
            f.path.hash(&mut h);
            f.text.hash(&mut h);
            f.is_compilation_unit.hash(&mut h);
        }
        self.files.len().hash(&mut h);
        self.include_dirs.hash(&mut h);
        for d in self.defines {
            d.name.hash(&mut h);
            d.value.hash(&mut h);
        }
        self.defines.len().hash(&mut h);
        self.extra_args.hash(&mut h);
        self.single_unit.hash(&mut h);
        self.timescale.hash(&mut h);
        self.top.hash(&mut h);
        h.finish()
    }
}

/// Hash everything in `params` that affects what slang compiles. Equal
/// hashes mean an identical compile (up to hash collisions).
#[must_use]
pub fn compilation_inputs_hash(params: &ElaborateParams) -> u64 {
    CompilationInputs {
        files: &params.files,
        include_dirs: &params.include_dirs,
        defines: &params.defines,
        extra_args: &params.extra_args,
        single_unit: params.single_unit,
        timescale: params.timescale.as_deref(),
        top: params.top.as_deref(),
    }
    .hash()
}

/// Hash the preprocessor inputs of an `expandMacro` request — everything
/// except `target_path` / `position` (per-request) and `input_hash` itself.
#[must_use]
pub fn expand_inputs_hash(params: &ExpandMacroParams) -> u64 {
    CompilationInputs {
        files: &params.files,
        include_dirs: &params.include_dirs,
        defines: &params.defines,
        extra_args: &params.extra_args,
        single_unit: params.single_unit,
        timescale: params.timescale.as_deref(),
        top: None,
    }
    .hash()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> ElaborateParams {
        ElaborateParams {
            files: vec![SourceFile {
                path: "/p/a.sv".into(),
                text: "module a; endmodule\n".into(),
                is_compilation_unit: true,
            }],
            include_dirs: vec!["/p/inc".into()],
            defines: vec![],
            top: None,
            extra_args: vec![],
            single_unit: false,
            timescale: None,
        }
    }

    /// Identical requests hash identically.
    #[test]
    fn equal_inputs_hash_equal() {
        assert_eq!(compilation_inputs_hash(&params()), compilation_inputs_hash(&params()));
    }

    /// Regression: the elaborate hash ignored `single_unit` and `timescale`,
    /// so changing only those looked like "inputs unchanged" and the
    /// compile was skipped.
    #[test]
    fn regression_single_unit_and_timescale_change_the_hash() {
        let base = compilation_inputs_hash(&params());
        let mut su = params();
        su.single_unit = true;
        assert_ne!(compilation_inputs_hash(&su), base);
        let mut ts = params();
        ts.timescale = Some("1ns/1ps".into());
        assert_ne!(compilation_inputs_hash(&ts), base);
    }

    /// Every other field participates too.
    #[test]
    fn every_field_changes_the_hash() {
        let base = compilation_inputs_hash(&params());
        let edits: Vec<fn(&mut ElaborateParams)> = vec![
            |p| p.files[0].text.push(' '),
            |p| p.files[0].is_compilation_unit = false,
            |p| p.include_dirs.push("/q".into()),
            |p| p.defines.push(MacroDefine { name: "X".into(), value: None }),
            |p| p.extra_args.push("--x".into()),
            |p| p.top = Some("tb".into()),
        ];
        for edit in edits {
            let mut p = params();
            edit(&mut p);
            assert_ne!(compilation_inputs_hash(&p), base);
        }
    }
}
