use super::*;

#[derive(Clone)]
pub(crate) struct GitRequestProcessor;

impl GitRequestProcessor {
    pub(crate) fn new() -> Self {
        Self
    }

    pub(crate) async fn git_diff_to_remote(
        &self,
        _params: GitDiffToRemoteParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        // Remote clients request this whenever they open a thread. A branch that isn't on any
        // remote gets diffed against the remote's default branch instead, which for a fork that
        // trails upstream comes to many megabytes. Relaying a response that large over remote
        // control coincides with the backend closing the client's stream, after which the client
        // reconnects and asks for the diff again. Fail without running git, the same way the
        // request fails for a cwd outside a git repository.
        Err(invalid_request("gitDiffToRemote is disabled"))
    }
}
