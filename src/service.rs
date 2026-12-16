//! Service abstraction for language servers.

pub use self::client::{Client, ClientSocket, RequestStream, ResponseSink, progress};

pub use self::pending::Pending;
pub use self::state::{ServerState, State};

use std::fmt::{self, Debug, Display, Formatter};
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::future::{self, BoxFuture, FutureExt};
use gen_lsp_types::LspAny;
use tower::Service;

use crate::LanguageServer;
use crate::jsonrpc::{
    Error, ErrorCode, FromParams, IntoResponse, Method, Request, Response, Router,
};

pub mod layers;

mod client;
mod pending;
mod state;

/// Error that occurs when attempting to call the language server after it has already exited.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExitedError(());

impl std::error::Error for ExitedError {}

impl Display for ExitedError {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        f.write_str("language server has exited")
    }
}

/// Error returned by [`LspServiceBuilder::override_method`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MethodOverrideError {
    /// The builder has no handler for this method.
    NotRegistered(&'static str),
    /// The method is reserved for the LSP lifecycle or request cancellation.
    Reserved(&'static str),
}

impl std::error::Error for MethodOverrideError {}

impl Display for MethodOverrideError {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        match self {
            Self::NotRegistered(name) => write!(f, "method `{name}` is not registered"),
            Self::Reserved(name) => write!(f, "cannot override reserved method `{name}`"),
        }
    }
}

/// Service abstraction for the Language Server Protocol.
///
/// This service takes an incoming JSON-RPC message as input and produces an outgoing message as
/// output. If the incoming message is a server notification or a client response, then the
/// corresponding response will be `None`.
///
/// This implements [`tower::Service`] in order to remain independent from the underlying transport
/// and to facilitate further abstraction with middleware.
///
/// Pending requests can be canceled by issuing a [`$/cancelRequest`] notification.
///
/// [`$/cancelRequest`]: https://microsoft.github.io/language-server-protocol/specification#cancelRequest
///
/// The service shuts down and stops serving requests after the [`exit`] notification is received.
///
/// [`exit`]: https://microsoft.github.io/language-server-protocol/specification#exit
#[derive(Debug)]
pub struct LspService<S> {
    inner: Router<S, ExitedError>,
    state: Arc<ServerState>,
}

impl<S: LanguageServer> LspService<S> {
    /// Creates a new `LspService` with the given server backend, also returning a channel for
    /// server-to-client communication.
    pub fn new<F>(init: F) -> (Self, ClientSocket)
    where
        F: FnOnce(Client) -> S,
    {
        Self::build(init).finish()
    }

    /// Starts building a new `LspService`.
    ///
    /// Returns an `LspServiceBuilder`, which allows adding custom JSON-RPC methods to the server.
    pub fn build<F>(init: F) -> LspServiceBuilder<S>
    where
        F: FnOnce(Client) -> S,
    {
        Self::build_with_method_set::<_, true>(init)
    }

    /// Starts building a new `LspService` with only LSP lifecycle and cancellation methods.
    ///
    /// The resulting service handles `initialize`, `initialized`, `shutdown`, `exit`, and
    /// `$/cancelRequest`. Use [`LspServiceBuilder::custom_method`] to register any other methods
    /// implemented by the server.
    ///
    /// Unlike [`LspService::build`], this constructor does not register the default
    /// [`LanguageServer`] method implementations. This can substantially reduce binary size for
    /// servers that implement only a small subset of LSP methods.
    pub fn build_with_lifecycle_methods<F>(init: F) -> LspServiceBuilder<S>
    where
        F: FnOnce(Client) -> S,
    {
        Self::build_with_method_set::<_, false>(init)
    }

    fn build_with_method_set<F, const INCLUDE_ALL_METHODS: bool>(init: F) -> LspServiceBuilder<S>
    where
        F: FnOnce(Client) -> S,
    {
        let state = Arc::new(ServerState::new());

        let (client, socket) = Client::new(state.clone());
        let inner = Router::new(init(client.clone()));
        let pending = Arc::new(Pending::new());

        LspServiceBuilder {
            inner: crate::server::generated::register_lsp_methods::<S, INCLUDE_ALL_METHODS>(
                inner,
                state.clone(),
                pending.clone(),
                client,
            ),
            state,
            pending,
            socket,
        }
    }

    /// Returns a reference to the inner server.
    #[must_use]
    pub fn inner(&self) -> &S {
        self.inner.inner()
    }
}

impl<S: LanguageServer> Service<Request> for LspService<S> {
    type Response = Option<Response>;
    type Error = ExitedError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match self.state.get() {
            State::Initializing => Poll::Pending,
            State::Exited => Poll::Ready(Err(ExitedError(()))),
            _ => self.inner.poll_ready(cx),
        }
    }

    fn call(&mut self, req: Request) -> Self::Future {
        if self.state.get() == State::Exited {
            return future::err(ExitedError(())).boxed();
        }

        let fut = self.inner.call(req);

        Box::pin(async move {
            let response = fut.await?;

            match response.as_ref().and_then(|res| res.error()) {
                Some(Error {
                    code: ErrorCode::MethodNotFound,
                    data: Some(LspAny::String(m)),
                    ..
                }) if m.starts_with("$/") => Ok(None),
                _ => Ok(response),
            }
        })
    }
}

/// A builder to customize the properties of an `LspService`.
///
/// To construct an `LspServiceBuilder`, refer to [`LspService::build`] or
/// [`LspService::build_with_lifecycle_methods`].
pub struct LspServiceBuilder<S> {
    inner: Router<S, ExitedError>,
    state: Arc<ServerState>,
    pending: Arc<Pending>,
    socket: ClientSocket,
}

impl<S: LanguageServer> LspServiceBuilder<S> {
    /// Defines a custom JSON-RPC request or notification with the given method `name` and handler.
    ///
    /// If a handler is already registered for `name`, it stays in place.
    /// Use [`Self::override_method`] to replace it.
    ///
    /// # Handler varieties
    ///
    /// Fundamentally, any inherent `async fn(&self)` method defined directly on the language
    /// server backend could be considered a valid method handler.
    ///
    /// Handlers may include a single `params` argument whose type implements
    /// [`serde::de::DeserializeOwned`] and [`Send`].
    ///
    /// Handlers which return `()` are treated as **notifications**, while those which return
    /// [`jsonrpc::Result<T>`](crate::jsonrpc::Result) are treated as **requests**.
    ///
    /// The `T` in `Result<T>` must implement [`serde::Serialize`]
    /// and [`Send`]. If [`serde_json::to_value`] fails to serialize the result,
    /// the client receives JSON-RPC error `-32603` (Internal Error).
    ///
    /// # Examples
    ///
    /// ```rust
    /// use serde_json::{json, Value};
    /// use tower_lsp_server::jsonrpc::Result;
    /// use tower_lsp_server::gen_lsp_types::*;
    /// use tower_lsp_server::{LanguageServer, LspService};
    ///
    /// struct Mock;
    ///
    /// // Implementation of `LanguageServer` omitted...
    /// # impl LanguageServer for Mock {
    /// #     async fn initialize(&self, _: InitializeParams) -> Result<InitializeResult> {
    /// #         Ok(InitializeResult::default())
    /// #     }
    /// #
    /// #     async fn shutdown(&self) -> Result<()> {
    /// #         Ok(())
    /// #     }
    /// # }
    ///
    /// impl Mock {
    ///     async fn request(&self) -> Result<i32> {
    ///         Ok(123)
    ///     }
    ///
    ///     async fn request_params(&self, params: Vec<String>) -> Result<Value> {
    ///         Ok(json!({"num_elems":params.len()}))
    ///     }
    ///
    ///     async fn notification(&self) {
    ///         // ...
    ///     }
    ///
    ///     async fn notification_params(&self, params: Value) {
    ///         // ...
    /// #       let _ = params;
    ///     }
    /// }
    ///
    /// let (service, socket) = LspService::build(|_| Mock)
    ///     .custom_method("custom/request", Mock::request)
    ///     .custom_method("custom/requestParams", Mock::request_params)
    ///     .custom_method("custom/notification", Mock::notification)
    ///     .custom_method("custom/notificationParams", Mock::notification_params)
    ///     .finish();
    /// ```
    #[must_use]
    pub fn custom_method<P, R, F>(mut self, name: &'static str, callback: F) -> Self
    where
        P: FromParams,
        R: IntoResponse,
        F: for<'a> Method<&'a S, P, R> + Clone + Send + Sync + 'static,
    {
        let layer = layers::Normal::new(self.state.clone(), self.pending.clone());
        self.inner.method(name, callback, layer);
        self
    }

    /// Replaces the handler for a registered request or notification.
    ///
    /// Use this to extend a standard LSP method while keeping the other
    /// handlers registered by [`LspService::build`]. Initialization checks
    /// and request cancellation still apply.
    ///
    /// As with [`Self::custom_method`], the handler's signature determines
    /// whether it handles a request or a notification. The caller must
    /// ensure the signature matches what the client sends and expects.
    ///
    /// # Errors
    ///
    /// Returns [`MethodOverrideError`] if `name` is unregistered or reserved.
    /// The reserved methods are `initialize`, `initialized`, `shutdown`,
    /// `exit`, and `$/cancelRequest`.
    ///
    /// # Examples
    ///
    /// A client extension may expect additional fields in hover responses.
    ///
    /// ```rust
    /// use serde_json::{json, Value};
    /// use tower_lsp_server::gen_lsp_types::HoverParams;
    /// use tower_lsp_server::jsonrpc::Result;
    /// use tower_lsp_server::LspService;
    /// # use tower_lsp_server::gen_lsp_types::*;
    /// # struct Backend;
    /// # impl tower_lsp_server::LanguageServer for Backend {
    /// #     async fn initialize(
    /// #         &self, _: InitializeParams,
    /// #     ) -> Result<InitializeResult> {
    /// #         Ok(InitializeResult::default())
    /// #     }
    /// #     async fn shutdown(&self) -> Result<()> { Ok(()) }
    /// # }
    ///
    /// impl Backend {
    ///     async fn extended_hover(&self, _: HoverParams) -> Result<Value> {
    ///         Ok(json!({"contents": "Example", "actions": []}))
    ///     }
    /// }
    ///
    /// let (service, socket) = LspService::build(|_| Backend)
    ///     .override_method("textDocument/hover", Backend::extended_hover)
    ///     .expect("hover is registered by default")
    ///     .finish();
    /// ```
    pub fn override_method<P, R, F>(
        mut self,
        name: &'static str,
        callback: F,
    ) -> Result<Self, MethodOverrideError>
    where
        P: FromParams,
        R: IntoResponse,
        F: for<'a> Method<&'a S, P, R> + Clone + Send + Sync + 'static,
    {
        if matches!(
            name,
            "initialize" | "initialized" | "shutdown" | "exit" | "$/cancelRequest"
        ) {
            return Err(MethodOverrideError::Reserved(name));
        }

        if !self.inner.remove_method(name) {
            return Err(MethodOverrideError::NotRegistered(name));
        }

        Ok(self.custom_method(name, callback))
    }

    /// Constructs the `LspService` and returns it, along with a channel for server-to-client
    /// communication.
    #[must_use]
    pub fn finish(self) -> (LspService<S>, ClientSocket) {
        let Self {
            inner,
            state,
            socket,
            ..
        } = self;

        (LspService { inner, state }, socket)
    }
}

impl<S: Debug> Debug for LspServiceBuilder<S> {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        f.debug_struct("LspServiceBuilder")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use gen_lsp_types::{CodeAction, HoverParams, InitializeParams, InitializeResult};
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;
    use crate::jsonrpc::{Result, not_initialized_error};

    #[derive(Debug)]
    struct Mock;

    impl LanguageServer for Mock {
        async fn initialize(&self, _: InitializeParams) -> Result<InitializeResult> {
            Ok(InitializeResult::default())
        }

        async fn shutdown(&self) -> Result<()> {
            Ok(())
        }
    }

    #[expect(clippy::unused_async)]
    impl Mock {
        // This handler should never resolve...
        async fn pending_code_action(&self, _: CodeAction) -> Result<CodeAction> {
            future::pending().await
        }

        async fn extended_hover(&self, _: HoverParams) -> Result<LspAny> {
            Ok(json!({"contents": "Example", "actions": []}))
        }

        async fn custom_request(&self, params: i32) -> Result<i32> {
            Ok(params)
        }
    }

    fn initialize_request(id: i64) -> Request {
        Request::build("initialize")
            .params(json!({"capabilities":{}}))
            .id(id)
            .finish()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initializes_only_once() {
        let (mut service, _) = LspService::build_with_lifecycle_methods(|_| Mock).finish();

        let request = initialize_request(1);

        let response = service.ready().await.unwrap().call(request.clone()).await;
        let ok = Response::from_ok(1.into(), json!({"capabilities":{}}));
        assert_eq!(response, Ok(Some(ok)));

        let response = service.ready().await.unwrap().call(request).await;
        let err = Response::from_error(1.into(), Error::invalid_request());
        assert_eq!(response, Ok(Some(err)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialized_notification() {
        let (mut service, _) = LspService::build_with_lifecycle_methods(|_| Mock).finish();

        service
            .ready()
            .await
            .unwrap()
            .call(initialize_request(1))
            .await
            .unwrap();

        let initialized = Request::build("initialized").params(json!({})).finish();
        let response = service.ready().await.unwrap().call(initialized).await;
        assert_eq!(response, Ok(None));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refuses_requests_after_shutdown() {
        let (mut service, _) = LspService::build_with_lifecycle_methods(|_| Mock).finish();

        let initialize = initialize_request(1);
        let response = service.ready().await.unwrap().call(initialize).await;
        let ok = Response::from_ok(1.into(), json!({"capabilities":{}}));
        assert_eq!(response, Ok(Some(ok)));

        let shutdown = Request::build("shutdown").id(1).finish();
        let response = service.ready().await.unwrap().call(shutdown.clone()).await;
        let ok = Response::from_ok(1.into(), json!(null));
        assert_eq!(response, Ok(Some(ok)));

        let response = service.ready().await.unwrap().call(shutdown).await;
        let err = Response::from_error(1.into(), Error::invalid_request());
        assert_eq!(response, Ok(Some(err)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn exit_notification() {
        let (mut service, _) = LspService::build_with_lifecycle_methods(|_| Mock).finish();

        let exit = Request::build("exit").finish();
        let response = service.ready().await.unwrap().call(exit.clone()).await;
        assert_eq!(response, Ok(None));

        let ready = future::poll_fn(|cx| service.poll_ready(cx)).await;
        assert_eq!(ready, Err(ExitedError(())));
        assert_eq!(service.call(exit).await, Err(ExitedError(())));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lifecycle_builder_omits_other_methods() {
        let (mut service, _) = LspService::build_with_lifecycle_methods(|_| Mock).finish();

        let initialize = initialize_request(1);
        service
            .ready()
            .await
            .unwrap()
            .call(initialize)
            .await
            .unwrap();

        let request = Request::build("codeAction/resolve")
            .params(json!({"title":""}))
            .id(2)
            .finish();
        let response = service.ready().await.unwrap().call(request).await;
        let mut error = Error::method_not_found();
        error.data = Some(LspAny::from("codeAction/resolve"));
        let error = Response::from_error(2.into(), error);
        assert_eq!(response, Ok(Some(error)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancels_pending_requests() {
        let (service, _) = LspService::build_with_lifecycle_methods(|_| Mock)
            .custom_method("codeAction/resolve", Mock::pending_code_action)
            .finish();
        assert_cancels_pending_request(service).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancels_overridden_requests() {
        let (service, _) = LspService::build(|_| Mock)
            .override_method("codeAction/resolve", Mock::pending_code_action)
            .unwrap()
            .finish();
        assert_cancels_pending_request(service).await;
    }

    async fn assert_cancels_pending_request(mut service: LspService<Mock>) {
        let initialize = initialize_request(1);
        let response = service.ready().await.unwrap().call(initialize).await;
        let ok = Response::from_ok(1.into(), json!({"capabilities":{}}));
        assert_eq!(response, Ok(Some(ok)));

        let pending_request = Request::build("codeAction/resolve")
            .params(json!({"title":""}))
            .id(1)
            .finish();

        let cancel_request = Request::build("$/cancelRequest")
            .params(json!({"id":1i32}))
            .finish();

        let pending_fut = service.ready().await.unwrap().call(pending_request);
        let cancel_fut = service.ready().await.unwrap().call(cancel_request);
        let (pending_response, cancel_response) = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            future::join(pending_fut, cancel_fut),
        )
        .await
        .expect("pending request was not cancelled");

        let canceled = Response::from_error(1.into(), Error::request_cancelled());
        assert_eq!(pending_response, Ok(Some(canceled)));
        assert_eq!(cancel_response, Ok(None));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn serves_custom_requests() {
        let (mut service, _) = LspService::build_with_lifecycle_methods(|_| Mock)
            .custom_method("custom", Mock::custom_request)
            .finish();

        let initialize = initialize_request(1);
        let response = service.ready().await.unwrap().call(initialize).await;
        let ok = Response::from_ok(1.into(), json!({"capabilities":{}}));
        assert_eq!(response, Ok(Some(ok)));

        let custom = Request::build("custom").params(123i32).id(1).finish();
        let response = service.ready().await.unwrap().call(custom).await;
        let ok = Response::from_ok(1.into(), json!(123i32));
        assert_eq!(response, Ok(Some(ok)));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn overrides_default_handler() {
        let (mut service, _) = LspService::build(|_| Mock)
            .override_method("textDocument/hover", Mock::extended_hover)
            .unwrap()
            // A later registration must leave the override in place.
            .custom_method("textDocument/hover", Mock::hover)
            .finish();

        let hover = Request::build("textDocument/hover")
            .params(json!({
                "textDocument": {"uri": "file:///test.rs"},
                "position": {"line": 0, "character": 0}
            }))
            .id(2)
            .finish();

        let response = service.ready().await.unwrap().call(hover.clone()).await;
        let err = Response::from_error(2.into(), not_initialized_error());
        assert_eq!(response, Ok(Some(err)));

        service
            .ready()
            .await
            .unwrap()
            .call(initialize_request(1))
            .await
            .unwrap();

        let response = service.ready().await.unwrap().call(hover).await;
        let ok = Response::from_ok(2.into(), json!({"contents": "Example", "actions": []}));
        assert_eq!(response, Ok(Some(ok)));
    }

    #[test]
    fn rejects_overrides_of_reserved_methods() {
        for name in [
            "initialize",
            "initialized",
            "shutdown",
            "exit",
            "$/cancelRequest",
        ] {
            let err = LspService::build(|_| Mock)
                .override_method(name, Mock::custom_request)
                .unwrap_err();
            assert_eq!(err, MethodOverrideError::Reserved(name));
        }
    }

    #[test]
    fn rejects_overrides_of_unregistered_methods() {
        let name = "textDocument/hover";
        let err = LspService::build_with_lifecycle_methods(|_| Mock)
            .override_method(name, Mock::extended_hover)
            .unwrap_err();
        assert_eq!(err, MethodOverrideError::NotRegistered(name));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn get_inner() {
        let (service, _) = LspService::build(|_| Mock).finish();

        service
            .inner()
            .initialize(InitializeParams::default())
            .await
            .unwrap();
    }
}
