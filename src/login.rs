//! The kubeconfig's login plugin (`exec`, as EKS, GKE, AKS and Teleport use),
//! run once per connection.
//!
//! kube-rs runs the plugin three times for each client it builds (for the TLS
//! identity, the `Authorization` header and the expiry), and podlight builds
//! two clients, so a plugin that took 2 s held a start or a context switch for
//! 12. [`take`] runs it once instead, off the async workers: a certificate goes
//! into the config as if the kubeconfig held it, and a token into a [`Login`]
//! that both clients share and that runs the plugin again when the token is
//! about to expire.

use std::{
    process::Stdio,
    sync::Arc,
    task::{Context, Poll},
};

use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use http::{HeaderValue, header::AUTHORIZATION};
use jiff::{SignedDuration, Timestamp};
use kube::{
    Config,
    config::{ExecConfig, ExecInteractiveMode},
};
use serde::Deserialize;
use tokio::sync::Mutex;

/// A token is renewed this long before it expires, so that none expires on its
/// way to the API server.
const MARGIN: SignedDuration = SignedDuration::from_secs(60);

/// What the plugin prints: an `ExecCredential` with its `status`.
#[derive(Deserialize)]
struct Credential {
    status: Option<Status>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Status {
    token: Option<String>,
    client_certificate_data: Option<String>,
    client_key_data: Option<String>,
    expiration_timestamp: Option<Timestamp>,
}

struct Token {
    header: HeaderValue,
    expires: Option<Timestamp>,
}

impl Token {
    fn new(token: &str, expires: Option<Timestamp>) -> Result<Self> {
        let mut header = HeaderValue::try_from(format!("Bearer {token}"))
            .map_err(|_| anyhow!("the login plugin gave a token that is not valid in a header"))?;
        header.set_sensitive(true);
        Ok(Token { header, expires })
    }

    fn expiring(&self) -> bool {
        self.expires.is_some_and(|at| Timestamp::now() + MARGIN >= at)
    }
}

/// The plugin's token, shared by a connection's clients.
pub struct Login {
    exec: ExecConfig,
    token: Mutex<Token>,
}

impl Login {
    /// The `Authorization` header, from a new run of the plugin when the token
    /// is about to expire. Requests that come meanwhile wait for that one run.
    ///
    /// The run is a task of its own: the request that started it may be dropped
    /// (its view closed, a time limit), and a plugin stopped half way may have
    /// used up its refresh token without saving the new one.
    async fn header(self: &Arc<Self>) -> Result<HeaderValue> {
        {
            let token = self.token.lock().await;
            if !token.expiring() {
                return Ok(token.header.clone());
            }
        }
        let login = self.clone();
        tokio::spawn(async move {
            let mut token = login.token.lock().await;
            // Another request's run may have renewed it since.
            if token.expiring() {
                let s = run(&login.exec).await?;
                let new =
                    s.token.ok_or_else(|| anyhow!("login plugin {} gave no token this time", name(&login.exec)))?;
                *token = Token::new(&new, s.expiration_timestamp)?;
            }
            Ok(token.header.clone())
        })
        .await?
    }
}

/// Run the config's login plugin, if that is how it logs in, and take it out
/// of the config so that kube does not run it too. The order is kube's: a
/// password, a token or a token file in the kubeconfig wins over the plugin.
pub async fn take(config: &mut Config) -> Result<Option<Arc<Login>>> {
    let auth = &mut config.auth_info;
    let other = auth.auth_provider.is_some()
        || (auth.username.is_some() && auth.password.is_some())
        || auth.token.is_some()
        || auth.token_file.is_some();
    if other {
        return Ok(None);
    }
    let Some(exec) = auth.exec.take() else { return Ok(None) };
    let s = run(&exec).await?;
    let pair = s.client_certificate_data.zip(s.client_key_data);
    if pair.is_none() && s.token.is_none() {
        bail!("login plugin {} gave neither a token nor a certificate and its key", name(&exec));
    }
    if let Some((cert, key)) = pair {
        let b64 = |pem: String| base64::engine::general_purpose::STANDARD.encode(pem);
        auth.client_certificate_data = Some(b64(cert));
        auth.client_key_data = Some(b64(key).into());
    }
    let Some(token) = s.token else { return Ok(None) };
    let token = Mutex::new(Token::new(&token, s.expiration_timestamp)?);
    Ok(Some(Arc::new(Login { exec, token })))
}

fn name(exec: &ExecConfig) -> &str {
    exec.command.as_deref().unwrap_or("(no command)")
}

/// One run of the plugin, as kubectl runs it: what it may ask and what it is
/// told (`KUBERNETES_EXEC_INFO`) follow the kubeconfig. Dropping this does not
/// stop the plugin (see [`Login::header`]).
async fn run(exec: &ExecConfig) -> Result<Status> {
    let command = exec.command.as_deref().ok_or_else(|| anyhow!("the kubeconfig's login plugin has no command"))?;
    let interactive = exec.interactive_mode != Some(ExecInteractiveMode::Never);
    let mut spec = serde_json::json!({ "interactive": interactive });
    if exec.provide_cluster_info {
        let cluster =
            exec.cluster.as_ref().ok_or_else(|| anyhow!("no cluster to tell login plugin {command} about"))?;
        spec["cluster"] = serde_json::to_value(cluster)?;
    }
    let info = serde_json::json!({ "apiVersion": exec.api_version, "kind": "ExecCredential", "spec": spec });

    let mut cmd = tokio::process::Command::new(command);
    cmd.args(exec.args.iter().flatten());
    for var in exec.env.iter().flatten() {
        if let (Some(name), Some(value)) = (var.get("name"), var.get("value")) {
            cmd.env(name, value);
        }
    }
    cmd.env("KUBERNETES_EXEC_INFO", info.to_string());
    // One that may ask something gets the terminal.
    if interactive {
        cmd.stdin(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        cmd.stdin(Stdio::null()).stderr(Stdio::piped());
    }
    let out = cmd.stdout(Stdio::piped()).spawn();
    let out = match out {
        Ok(child) => child.wait_with_output().await,
        Err(e) => Err(e),
    };
    // One message with the cause in it: a context switch shows only the outermost.
    let out = out.map_err(|e| {
        let hint = exec.install_hint.as_deref().map(|h| format!(" ({})", h.trim())).unwrap_or_default();
        anyhow!("running login plugin {command}: {e}{hint}")
    })?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.trim();
        bail!("login plugin {command} failed ({}){}{said}", out.status, if said.is_empty() { "" } else { ": " });
    }
    // JSON, or YAML, which client-go reads too. What it printed may hold the
    // token, so an error does not quote it.
    let credential: Option<Credential> =
        serde_json::from_slice(&out.stdout).ok().or_else(|| serde_yaml::from_slice(&out.stdout).ok());
    credential
        .ok_or_else(|| anyhow!("login plugin {command} did not print an ExecCredential"))?
        .status
        .ok_or_else(|| anyhow!("login plugin {command} printed an ExecCredential without a status"))
}

/// A tower layer that adds the token to each request; without a [`Login`] it
/// passes requests on as they are.
#[derive(Clone)]
pub struct LoginLayer(pub Option<Arc<Login>>);

impl<S> tower_layer::Layer<S> for LoginLayer {
    type Service = LoggedIn<S>;
    fn layer(&self, inner: S) -> LoggedIn<S> {
        LoggedIn { inner, login: self.0.clone() }
    }
}

#[derive(Clone)]
pub struct LoggedIn<S> {
    inner: S,
    login: Option<Arc<Login>>,
}

impl<S, B> tower_service::Service<http::Request<B>> for LoggedIn<S>
where
    S: tower_service::Service<http::Request<B>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Into<tower::BoxError>,
    B: Send + 'static,
{
    type Response = S::Response;
    type Error = tower::BoxError;
    type Future = std::pin::Pin<Box<dyn Future<Output = Result<S::Response, tower::BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, mut req: http::Request<B>) -> Self::Future {
        // The service that was polled ready goes with this request; its clone stays.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let login = self.login.clone();
        Box::pin(async move {
            if let Some(login) = login {
                req.headers_mut().insert(AUTHORIZATION, login.header().await?);
            }
            inner.call(req).await.map_err(Into::into)
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tower_layer::Layer as _;
    use tower_service::Service as _;

    /// A config that logs in with a shell script; the script's `$0` is a file
    /// that gets one `x` per run.
    fn config(test: &str, script: &str) -> (Config, std::path::PathBuf) {
        let calls = std::env::temp_dir().join(format!("podlight-login-{test}-{}", std::process::id()));
        let _ = std::fs::remove_file(&calls);
        let mut c = Config::new("http://127.0.0.1:9".parse().unwrap());
        c.auth_info.exec = Some(
            serde_json::from_value(serde_json::json!({
                "apiVersion": "client.authentication.k8s.io/v1",
                "command": "sh",
                "args": ["-c", format!("printf x >> \"$0\"; {script}"), calls],
                "interactiveMode": "Never",
                "env": [{ "name": "WHO", "value": "me" }],
            }))
            .unwrap(),
        );
        (c, calls)
    }

    fn runs(calls: &std::path::Path) -> usize {
        std::fs::read(calls).map_or(0, |b| b.len())
    }

    /// Gives back the request's `Authorization` header.
    #[derive(Clone)]
    struct Echo;

    impl tower_service::Service<http::Request<()>> for Echo {
        type Response = Option<HeaderValue>;
        type Error = std::convert::Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;
        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
        fn call(&mut self, req: http::Request<()>) -> Self::Future {
            std::future::ready(Ok(req.headers().get(AUTHORIZATION).cloned()))
        }
    }

    async fn sent(login: &Option<Arc<Login>>) -> Option<HeaderValue> {
        LoginLayer(login.clone()).layer(Echo).call(http::Request::new(())).await.unwrap()
    }

    #[tokio::test]
    async fn a_token_takes_one_run_for_two_clients() {
        let (mut c, calls) = config(
            "token",
            r#"echo "{\"status\":{\"token\":\"$WHO\",\"expirationTimestamp\":\"2999-01-01T00:00:00Z\"}}""#,
        );
        let login = take(&mut c).await.unwrap();
        for _ in 0..2 {
            kube::client::ClientBuilder::try_from(c.clone()).unwrap();
            assert_eq!(sent(&login).await.unwrap(), "Bearer me");
        }
        assert_eq!(runs(&calls), 1);
        let _ = std::fs::remove_file(calls);
    }

    #[tokio::test]
    async fn an_expiring_token_is_renewed() {
        // The first run's token has expired; the second one's lasts.
        let (mut c, calls) = config(
            "renew",
            r#"n=$(wc -c < "$0" | tr -d ' '); [ "$n" = 1 ] && y=2001 || y=2999
               echo "{\"status\":{\"token\":\"t$n\",\"expirationTimestamp\":\"$y-01-01T00:00:00Z\"}}""#,
        );
        let login = take(&mut c).await.unwrap();
        let (a, b) = tokio::join!(sent(&login), sent(&login));
        assert_eq!((a.unwrap(), b.unwrap()), ("Bearer t2".parse().unwrap(), "Bearer t2".parse().unwrap()));
        assert_eq!(runs(&calls), 2, "both requests share one renewal");
        let _ = std::fs::remove_file(calls);
    }

    #[tokio::test]
    async fn a_dropped_request_does_not_stop_the_renewal() {
        let (mut c, calls) = config(
            "drop",
            r#"n=$(wc -c < "$0" | tr -d ' '); [ "$n" = 1 ] && y=2001 || { y=2999; sleep 0.3; }
               echo "{\"status\":{\"token\":\"t$n\",\"expirationTimestamp\":\"$y-01-01T00:00:00Z\"}}""#,
        );
        let login = take(&mut c).await.unwrap();
        let cut = tokio::time::timeout(std::time::Duration::from_millis(100), sent(&login)).await;
        assert!(cut.is_err(), "the view closed while the plugin ran");
        assert_eq!(sent(&login).await.unwrap(), "Bearer t2", "that run's token");
        assert_eq!(runs(&calls), 2);
        let _ = std::fs::remove_file(calls);
    }

    #[tokio::test]
    async fn a_certificate_goes_into_the_config() {
        let (mut c, calls) = config("cert", r#"printf 'status: {clientCertificateData: CERT, clientKeyData: KEY}'"#);
        let login = take(&mut c).await.unwrap();
        assert!(login.is_none() && c.auth_info.exec.is_none());
        assert_eq!(c.auth_info.client_certificate_data.as_deref(), Some("Q0VSVA=="));
        assert!(c.auth_info.client_key_data.is_some());
        assert_eq!(sent(&login).await, None);
        assert_eq!(runs(&calls), 1);
        let _ = std::fs::remove_file(calls);
    }

    #[tokio::test]
    async fn failures_say_why_and_never_quote_the_output() {
        for (script, want) in [
            ("echo 'sign in first' >&2; exit 3", "sign in first"),
            ("echo SECRET", "did not print an ExecCredential"),
            (r#"echo '{"kind":"ExecCredential"}'"#, "without a status"),
            (r#"echo '{"status":{"clientCertificateData":"SECRET"}}'"#, "neither a token nor a certificate"),
        ] {
            let (mut c, calls) = config("fail", script);
            let e = take(&mut c).await.err().unwrap().to_string();
            assert!(e.contains(want) && !e.contains("SECRET"), "{e}");
            let _ = std::fs::remove_file(calls);
        }
        let (mut c, _) = config("missing", "");
        let exec = c.auth_info.exec.as_mut().unwrap();
        (exec.command, exec.install_hint) = (Some("podlight-no-such-plugin".into()), Some("brew install it".into()));
        let e = take(&mut c).await.err().unwrap().to_string();
        assert!(e.contains("podlight-no-such-plugin: No such file") && e.contains("brew install it"), "{e}");
    }

    #[tokio::test]
    async fn a_token_in_the_kubeconfig_wins() {
        let (mut c, calls) = config("wins", "exit 1");
        c.auth_info.token = Some("abc".to_string().into());
        assert!(take(&mut c).await.unwrap().is_none());
        assert_eq!(runs(&calls), 0);
    }
}
