//! Builds a service's router from its table in [`emerald_contracts::routes`],
//! so the table is what is served: a handler is chosen by route id in an
//! exhaustive `match`, and the method and path come from the table alone.

use axum::Router;
use axum::routing::{MethodFilter, MethodRouter};
use emerald_contracts::routes::{Method, Route};

fn filter(method: Method) -> MethodFilter {
    match method {
        Method::Get => MethodFilter::GET,
        Method::Post => MethodFilter::POST,
        Method::Put => MethodFilter::PUT,
        Method::Patch => MethodFilter::PATCH,
        Method::Delete => MethodFilter::DELETE,
    }
}

/// A router serving `routes`, each by what `handler` gives for its id.
pub fn mount<Id: Copy + 'static, S: Clone + Send + Sync + 'static>(
    routes: impl IntoIterator<Item = &'static Route<Id>>,
    handler: impl Fn(Id, MethodFilter) -> MethodRouter<S>,
) -> Router<S> {
    routes.into_iter().fold(Router::new(), |router, r| {
        router.route(r.path, handler(r.id, filter(r.method)))
    })
}
