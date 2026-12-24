use super::usage::ResponseLatency;

#[test]
fn latency_comes_back_from_json_with_every_digit() {
    // Without `float_roundtrip` in serde_json, both speeds lose their last digit.
    for (ttft_ms, total_ms, output_tokens) in [(36, 526, 20), (33, 537, 20)] {
        let latency = ResponseLatency::from_metrics(ttft_ms, total_ms, output_tokens);
        let json = serde_json::to_string(&latency).expect("serialize latency");
        let read: ResponseLatency = serde_json::from_str(&json).expect("read latency");
        assert_eq!(read, latency);
    }
}
