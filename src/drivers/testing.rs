//! A test application for the drivers and the facade.

use laravel::Application;

use crate::MultipayServiceProvider;

/// Run a test inside an application whose environment holds these variables.
pub(crate) async fn with_env(
    vars: Vec<(impl Into<String>, impl Into<String>)>,
    callback: impl AsyncFnOnce() -> (),
) {
    let app = Application::configure()
        .with_envs(vars)
        .with_providers(|providers| {
            providers.add(MultipayServiceProvider);
        })
        .create();

    app.scope(async || {
        // No request of a test reaches a gateway: one no fake answers fails instead.
        let _gateway = laravel::http::client::fake().prevent_stray_requests();

        callback().await;
    })
    .await;
}

/// The pairs of a form body a driver sent, decoded.
#[allow(dead_code)] // no driver's test uses it under every set of features
pub(crate) fn form(
    request: &laravel::http::client::Request,
) -> std::collections::BTreeMap<String, String> {
    url::form_urlencoded::parse(request.body())
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect()
}

/// The application's settings, for building a driver inside a test.
#[allow(dead_code)] // no driver's test uses it under every set of features
pub(crate) fn settings() -> crate::Settings {
    laravel::config().section::<crate::Settings>().clone()
}
