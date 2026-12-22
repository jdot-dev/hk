use super::*;

fn task() -> TaskSpec {
    serde_json::from_value(json!({
        "id":"test", "workdir":"/", "prompt":"task",
        "route":{"base_url":"opencode://native","model":"opencode/example-free"},
        "policy":{"name":"test","system_prompt":"test"}, "limits":{}, "tools":["read_file"]
    }))
    .unwrap()
}

fn finish(reason: &str) -> Value {
    json!({"type":"step_finish","part":{"cost":0,"reason":reason,"tokens":{"input":4,"output":2}}})
}

#[test]
fn only_a_complete_final_answer_can_finish_any_short_trace() {
    // Independent specification for all 137,257 words of length 0..=6 over these events.
    // Tool rounds must close before a final, nonempty text round. Errors are terminal.
    let grammar = regex::Regex::new(r"^(ST*U[TU]*M)*ST+F$").unwrap();
    let spec = task();
    let alphabet = [
        ('S', json!({"type":"step_start"})),
        ('T', json!({"type":"text","part":{"text":"ok"}})),
        ('U', json!({"type":"tool_use","part":{"tool":"read"}})),
        ('M', finish("tool-calls")),
        ('F', finish("stop")),
        ('L', finish("length")),
        ('E', json!({"type":"error"})),
    ];
    let mut count = 0;
    for len in 0..=6 {
        for mut code in 0..alphabet.len().pow(len) {
            let mut state = Transcript::default();
            let mut trace = String::new();
            let mut valid = true;
            for _ in 0..len {
                let (letter, event) = &alphabet[code % alphabet.len()];
                code /= alphabet.len();
                trace.push(*letter);
                valid = valid && state.observe(&spec, event).is_ok();
            }
            assert_eq!(
                valid && state.phase == Phase::Complete,
                grammar.is_match(&trace),
                "{trace}"
            );
            count += 1;
        }
    }
    assert_eq!(count, 137_257);
}

#[test]
fn costs_usage_limits_and_tool_permissions_are_checked_at_the_step_boundary() {
    let mut spec = task();
    let mut state = Transcript::default();
    let start = json!({"type":"step_start"});
    state.observe(&spec, &start).unwrap();
    state
        .observe(&spec, &json!({"type":"text","part":{"text":"answer"}}))
        .unwrap();
    let mut paid = finish("stop");
    paid["part"]["cost"] = json!(0.01);
    assert!(matches!(state.observe(&spec, &paid), Err(Fault::Cost)));
    let mut missing = finish("stop");
    missing["part"]["tokens"] = Value::Null;
    assert!(matches!(
        state.observe(&spec, &missing),
        Err(Fault::Invalid)
    ));

    let mut state = Transcript::default();
    spec.limits.token_budget = Some(5);
    state.observe(&spec, &start).unwrap();
    assert!(matches!(
        state.observe(&spec, &finish("stop")),
        Err(Fault::Budget)
    ));
    assert_eq!(state.usage.total_tokens, 6);

    let mut state = Transcript::default();
    spec.limits.token_budget = None;
    spec.limits.max_turns = 1;
    state.observe(&spec, &start).unwrap();
    let tool = |name| json!({"type":"tool_use","part":{"tool":name}});
    assert!(matches!(
        state.observe(&spec, &tool("bash")),
        Err(Fault::Invalid)
    ));
    state.observe(&spec, &tool("read")).unwrap();
    assert!(matches!(
        state.observe(&spec, &finish("tool-calls")),
        Err(Fault::Turns)
    ));
}
