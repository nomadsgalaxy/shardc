use std::collections::HashSet;
use std::sync::Arc;

use tonic::{Request, Response, Status};

use crate::cas::{CasError, CasStore};
use crate::coordinator::auth::AuthRole;
use crate::coordinator::service::{
    cas_err_to_status, cas_err_to_status_recorded, is_digest_visible_to, principal_max_pin_bytes,
    principal_namespace, register_principal_cas_quota, require_min_client_version,
    require_not_suspended, require_roles, require_trial_within_limits,
};
use crate::coordinator::state::{CAS_PIN_GRACE, CoordinatorState};
use crate::proto::action_cache_service_server::ActionCacheService;
use crate::proto::{ActionResult, PutActionResultRequest, PutActionResultResponse};
use crate::toolchain::is_safe_filename;
use crate::transport::extract_principal;

/// What a client may upload: a library compile, never something that gets executed or linked for a host.
const CLIENT_OUTPUT_EXTENSIONS: [&str; 3] = [".rlib", ".rmeta", ".d"];
pub const MAX_CLIENT_ACTION_STDERR_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub(crate) struct ActionCacheServiceImpl {
    pub(crate) state: Arc<CoordinatorState>,
}

fn validate_client_action_result(result: &ActionResult) -> Result<(), Status> {
    let refuse = |why: String| Err(Status::invalid_argument(why));
    if result.exit_code != 0 {
        return refuse(format!("exit_code {} cannot be cached", result.exit_code));
    }
    if !result.stdout.is_empty() || result.stderr.len() > MAX_CLIENT_ACTION_STDERR_BYTES {
        return refuse(format!(
            "stdout must be empty and stderr at most {MAX_CLIENT_ACTION_STDERR_BYTES} bytes"
        ));
    }
    if result.embeds_canonical_src_path
        || result.embeds_canonical_out_path
        || result.linked_glibc.is_some()
    {
        return refuse("only a portable library compile can be cached".to_string());
    }
    if result.outputs.is_empty() {
        return refuse("missing outputs".to_string());
    }
    let mut seen = HashSet::new();
    for out in &result.outputs {
        CasStore::validate_digest(&out.digest).map_err(cas_err_to_status)?;
        if out.is_executable
            || !is_safe_filename(&out.rel_path)
            || !CLIENT_OUTPUT_EXTENSIONS
                .iter()
                .any(|ext| out.rel_path.ends_with(ext))
            || !seen.insert(out.rel_path.as_str())
        {
            return refuse(format!("output {:?} cannot be cached", out.rel_path));
        }
    }
    Ok(())
}

#[tonic::async_trait]
impl ActionCacheService for ActionCacheServiceImpl {
    async fn put_action_result(
        &self,
        request: Request<PutActionResultRequest>,
    ) -> Result<Response<PutActionResultResponse>, Status> {
        let principal = extract_principal(&request)?;
        // Not Prewarmer: it writes the namespace every tenant reads.
        require_roles(
            &principal,
            &[AuthRole::Legacy, AuthRole::Tenant],
            "ActionCacheService/PutActionResult",
        )?;
        require_not_suspended(&principal)?;
        require_min_client_version(&self.state, &principal, request.metadata())?;
        require_trial_within_limits(&self.state, &principal)?;
        register_principal_cas_quota(&self.state, &principal);
        let req = request.into_inner();
        let ns = principal_namespace(&principal);
        CasStore::validate_digest(&req.action_key).map_err(cas_err_to_status)?;

        if !self.state.config.allow_client_action_cache_writes {
            return Ok(Response::new(PutActionResultResponse { stored: false }));
        }

        let result = req
            .result
            .ok_or_else(|| Status::invalid_argument("missing result"))?;
        validate_client_action_result(&result)?;

        // Held until the row is written, so eviction can't take a blob in between.
        let mut pins = Vec::with_capacity(result.outputs.len());
        for out in &result.outputs {
            let missing =
                || Status::failed_precondition(format!("{} is missing from CAS", out.rel_path));
            if !is_digest_visible_to(&self.state, ns, &out.digest) {
                return Err(missing());
            }
            match self
                .state
                .pin_or_verify_blob_any_tier(&out.digest, CAS_PIN_GRACE)
            {
                Ok((pin, size)) if size == out.size_bytes => pins.push(pin),
                Ok(_) => {
                    return Err(Status::invalid_argument(format!(
                        "{} size_bytes mismatch with CAS",
                        out.rel_path
                    )));
                }
                Err(CasError::NotFound(_)) => return Err(missing()),
                Err(err) => {
                    return Err(cas_err_to_status_recorded(
                        &self.state.admin_events,
                        "put_action_result CAS verify",
                        err,
                    ));
                }
            }
        }

        self.state
            .action_cache
            .put_in(ns, &req.action_key, &result)
            .map_err(|e| Status::internal(e.to_string()))?;

        if !req.session_id.is_empty() {
            self.state.pin_digests_for_session_in(
                ns,
                &req.session_id,
                principal_max_pin_bytes(&principal),
                result.outputs.iter().map(|o| o.digest.as_str()),
            );
        }
        Ok(Response::new(PutActionResultResponse { stored: true }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::OutputFile;

    fn library_result() -> ActionResult {
        ActionResult {
            outputs: vec![OutputFile {
                rel_path: "libheavy.rlib".to_string(),
                digest: blake3::hash(b"rlib").to_hex().to_string(),
                size_bytes: 4,
                is_executable: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn only_a_portable_library_compile_is_accepted() {
        validate_client_action_result(&library_result()).unwrap();

        type Break = fn(&mut ActionResult);
        let refused: [(&str, Break); 10] = [
            ("failed compile", |r| r.exit_code = 1),
            ("stdout", |r| r.stdout = b"x".to_vec()),
            ("huge stderr", |r| {
                r.stderr = vec![b'x'; MAX_CLIENT_ACTION_STDERR_BYTES + 1]
            }),
            ("baked source path", |r| r.embeds_canonical_src_path = true),
            ("no outputs", |r| r.outputs.clear()),
            ("executable", |r| r.outputs[0].is_executable = true),
            ("shared library", |r| {
                r.outputs[0].rel_path = "libheavy.so".to_string()
            }),
            ("path traversal", |r| {
                r.outputs[0].rel_path = "../libheavy.rlib".to_string()
            }),
            ("bad digest", |r| r.outputs[0].digest = "nope".to_string()),
            ("same name twice", |r| r.outputs.push(r.outputs[0].clone())),
        ];
        for (what, break_it) in refused {
            let mut result = library_result();
            break_it(&mut result);
            assert!(validate_client_action_result(&result).is_err(), "{what}");
        }
    }
}
