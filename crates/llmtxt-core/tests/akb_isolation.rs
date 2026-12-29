//! A withheld inclusion must have the same effect as an absent one.
use llmtxt_core::{hash_content, lmd::*};
use serde_json::json;
use std::cell::Cell;

struct Host {
    p: String,
    q: String,
    grants: usize,
    p_calls: Cell<usize>,
}

impl Host {
    fn new(p: usize, q: usize, grants: usize) -> Self {
        Self {
            p: "[[private]] ".repeat(p),
            q: "[[public]] ".repeat(q),
            grants,
            p_calls: Cell::new(0),
        }
    }

    fn body(&self, address: &str) -> &str {
        match address {
            "p" => &self.p,
            "q" => &self.q,
            _ => "ok",
        }
    }

    fn allowed(&self, address: &str) -> bool {
        if address == "p" {
            self.p_calls.set(self.p_calls.get() + 1);
            return self.p_calls.get() <= self.grants;
        }
        true
    }
}

impl Resolver for Host {
    fn resolve(&self, r: &Reference<'_>) -> Resolution {
        if !self.allowed(r.address) {
            return Resolution::Missing;
        }
        let body = self.body(r.address);
        Resolution::Found {
            address: r.address.into(),
            hash: hash_content(body),
            text: body.into(),
        }
    }
}

#[test]
fn second_admission_cannot_expose_the_size_of_a_withheld_document() {
    let run = |grants| {
        let host = Host::new(600, 100, grants);
        let out = expand("![[p]] ![[p]] ![[q]]", &host, Default::default());
        assert_eq!(host.p_calls.get(), 2 + grants);
        out
    };
    let missing = run(0);
    let refused = run(1);
    assert_eq!(missing.text.matches("[[public]]").count(), 100);
    let counts = |out: &Expanded| {
        (
            out.text.matches("[[public]]").count(),
            out.text.matches("⟨incomplete⟩").count(),
        )
    };
    assert_eq!(counts(&refused), counts(&missing));
    assert_eq!(
        json!([refused, refused.diagnostics]),
        json!([missing, missing.diagnostics])
    );
}
