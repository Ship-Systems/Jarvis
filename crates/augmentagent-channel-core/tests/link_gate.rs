use syn::visit::Visit;

struct PublicAsyncFunctions {
    violations: Vec<String>,
}

impl<'ast> Visit<'ast> for PublicAsyncFunctions {
    fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
        if matches!(function.vis, syn::Visibility::Public(_)) && function.sig.asyncness.is_some() {
            let gated = function
                .sig
                .inputs
                .first()
                .and_then(|argument| match argument {
                    syn::FnArg::Typed(argument) => match argument.ty.as_ref() {
                        syn::Type::Reference(reference) => match reference.elem.as_ref() {
                            syn::Type::Path(path) => path
                                .path
                                .segments
                                .last()
                                .is_some_and(|segment| segment.ident == "KnownContact"),
                            _ => false,
                        },
                        _ => false,
                    },
                    syn::FnArg::Receiver(_) => false,
                })
                .unwrap_or(false);
            if !gated {
                self.violations.push(function.sig.ident.to_string());
            }
        }
        syn::visit::visit_item_fn(self, function);
    }
}

#[test]
fn no_public_fetch_without_known_contact() {
    let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/link_context.rs"))
        .unwrap();
    let file = syn::parse_file(&source).unwrap();
    let mut functions = PublicAsyncFunctions {
        violations: Vec::new(),
    };
    functions.visit_file(&file);
    assert!(
        functions.violations.is_empty(),
        "public async link functions without a KnownContact: {:?}",
        functions.violations
    );
}
