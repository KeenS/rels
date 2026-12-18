#[test]
fn a_script_matches_program_parse() {
    let source = r#"
        RELATION S { note TEXT, blob BYTES } { KEY { note } };
        INSERT S RELATION { TUPLE { note "say \"hi\"", blob X'ab' } };
    "#;
    let program = rels_macros::rel!(
        r#"
        RELATION S { note TEXT, blob BYTES } { KEY { note } };
        INSERT S RELATION { TUPLE { note "say \"hi\"", blob X'ab' } };
    "#
    );
    let direct = rels::ast::Program::parse(source).expect("parse");
    assert_eq!(program, direct);
}
