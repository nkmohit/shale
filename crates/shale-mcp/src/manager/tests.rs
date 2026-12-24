use std::time::Duration;

use crate::client::CallHealth;
use crate::error::McpError;

use super::connection::health_for_error;

#[test]
fn a_page_to_visit_is_an_answer_of_a_healthy_server() {
    let page = McpError::UrlElicitationRequired {
        message: "Sign in first".to_owned(),
        data: None,
    };
    assert!(matches!(health_for_error(&page), CallHealth::Healthy));
    assert!(matches!(
        health_for_error(&McpError::Timeout(Duration::from_secs(1))),
        CallHealth::TransientFailure(_)
    ));
}
