use std::error::Error;

#[cfg(any(test, feature = "test-helpers"))]
pub fn assert_error_matches(err: reqwest::Error, alert_description: rustls::AlertDescription) {
    // Windows may discard the alert when the server closes the connection just after sending it:
    // the client then only sees that its connection was closed
    if cfg!(windows) && is_connection_closed_by_peer(&err) {
        return;
    }
    let rustls_err = match rustls_error_from_reqwest(&err) {
        Some(err) => err,
        None => panic!("{:?}", anyhow::Error::from(err)),
    };
    assert_matches::assert_matches!(
        rustls_err,
        rustls::Error::AlertReceived(des) if des == &alert_description
    );
}

#[cfg(any(test, feature = "test-helpers"))]
fn is_connection_closed_by_peer(err: &reqwest::Error) -> bool {
    std::iter::successors(err.source(), |&err| err.source())
        .filter_map(|err| err.downcast_ref::<std::io::Error>())
        .any(|err| {
            matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset
            )
        })
}

pub fn rustls_error_from_reqwest(err: &reqwest::Error) -> Option<&rustls::Error> {
    err.source()?
        .downcast_ref::<hyper_util::client::legacy::Error>()?
        .source()?
        .source()?
        .downcast_ref::<std::io::Error>()?
        .get_ref()?
        .downcast_ref::<rustls::Error>()
}
