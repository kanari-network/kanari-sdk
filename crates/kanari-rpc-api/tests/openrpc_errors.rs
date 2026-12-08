#[test]
fn openrpc_methods_have_errors() {
    let methods = kanari_rpc_api::methods::open_rpc_methods();
    assert!(!methods.is_empty());
    for m in &methods {
        assert!(!m.errors.is_empty(), "method {} missing errors", m.name);
    }
}
