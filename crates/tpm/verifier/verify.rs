/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Duration;

use eyre::{WrapErr, bail, ensure, eyre};
use rsa::pkcs8::EncodePublicKey;
use rsa::{BoxedUint, PublicKey as RsaPublicKey};
use rustls_pki_types::SubjectPublicKeyInfoDer;
use tpm::{Credential, EncryptedCredential, TpmName};
use tss_esapi::abstraction::{ak, ek};
use tss_esapi::constants::tss::TPMA_PERMANENT_ENDORSEMENTAUTHSET;
use tss_esapi::constants::{PropertyTag, SessionType};
use tss_esapi::handles::{AuthHandle, KeyHandle};
use tss_esapi::interface_types::algorithm::{
    AsymmetricAlgorithm, HashingAlgorithm, SignatureSchemeAlgorithm,
};
use tss_esapi::interface_types::session_handles::{AuthSession, PolicySession};
use tss_esapi::structures::{
    Digest, EncryptedSecret, IdObject, Public, RsaExponent, SymmetricDefinition,
};
use tss_esapi::traits::Marshall;
use tss_esapi::{Context, TctiNameConf};

// Synchronous ESYS calls override Esys_SetTimeout with an infinite wait. Keep
// the context on a worker so this one-shot CLI can exit even if a call hangs.
// Each TSS helper gets a fresh deadline covering all its internal commands.
struct CommandTimer {
    start: SyncSender<&'static str>,
    done: SyncSender<()>,
}

impl CommandTimer {
    fn supervise(
        timeout: Duration,
        verify: impl FnOnce(&Self) -> eyre::Result<()> + Send + 'static,
    ) -> eyre::Result<()> {
        let (start, attempts) = mpsc::sync_channel(0);
        let (done, finished) = mpsc::sync_channel(0);
        let worker = thread::Builder::new().spawn(move || verify(&Self { start, done }))?;
        for name in attempts {
            // The native call cannot be cancelled. Return to main without
            // joining it on timeout. Process exit closes the TPM connection.
            finished.recv_timeout(timeout).map_err(|err| match err {
                RecvTimeoutError::Timeout => eyre!("{name} timed out after {timeout:?}"),
                RecvTimeoutError::Disconnected => eyre!("TPM worker stopped during {name}"),
            })?;
        }
        worker.join().map_err(|_| eyre!("TPM worker panicked"))?
    }

    fn call<T>(&self, name: &'static str, operation: impl FnOnce() -> T) -> eyre::Result<T> {
        // Both channels are unbuffered so each call waits for its own timer.
        self.start
            .send(name)
            .map_err(|_| eyre!("TPM verifier stopped"))?;
        let result = operation();
        self.done
            .send(())
            .map_err(|_| eyre!("TPM verifier stopped"))?;
        Ok(result)
    }
}

struct Tpm<'a> {
    ctx: Context,
    timer: &'a CommandTimer,
}

impl Tpm<'_> {
    fn command<T>(
        &mut self,
        name: &'static str,
        command: impl FnOnce(&mut Context) -> tss_esapi::Result<T>,
    ) -> eyre::Result<T> {
        self.timer
            .call(name, || command(&mut self.ctx))?
            .wrap_err_with(|| format!("{name} failed"))
    }
}

pub(super) fn make_credential(tcti: TctiNameConf, timeout: Duration) -> eyre::Result<()> {
    CommandTimer::supervise(timeout, move |timer| {
        let ctx = timer
            .call("opening the TPM", || Context::new(tcti))?
            .wrap_err("could not open the TPM, check device access")?;
        let mut tpm = Tpm { ctx, timer };
        let result = verify(&mut tpm);
        // Drop flushes transient keys and sessions, including on verification errors.
        timer.call("TPM context cleanup", || drop(tpm))?;
        result
    })
}

fn verify(tpm: &mut Tpm<'_>) -> eyre::Result<()> {
    let permanent = tpm.command("TPM2_GetCapability (permanent attributes)", |ctx| {
        ctx.get_tpm_property(PropertyTag::Permanent)
    })?;
    check_endorsement_auth(permanent)?;

    // Use the same EK template and AK signing scheme as Scout.
    let ek_handle = tpm.command("RSA endorsement key creation", |ctx| {
        ek::create_ek_object(ctx, AsymmetricAlgorithm::Rsa, None)
    })?;
    let ak = tpm.command("attestation key creation", |ctx| {
        ak::create_ak(
            ctx,
            ek_handle,
            HashingAlgorithm::Sha256,
            SignatureSchemeAlgorithm::RsaPss,
            None,
            None,
        )
    })?;
    let ak_handle = tpm.command("attestation key loading", |ctx| {
        ak::load_ak(ctx, ek_handle, None, ak.out_private, ak.out_public)
    })?;

    let ek_public = read_ek_public(tpm, ek_handle)?;
    let ak_name = checked_ak_name(tpm, ak_handle)?;
    let credential = Credential::generate().wrap_err("could not generate a TPM credential")?;
    let challenge = tpm::make_credential(&ek_public, &ak_name, &credential)
        .wrap_err("software MakeCredential failed")?;
    let recovered = activate_credential(tpm, ak_handle, ek_handle, challenge)?;
    ensure!(
        recovered.value() == credential.as_bytes(),
        "the TPM returned a different credential"
    );
    Ok(())
}

// The TSS helpers use empty endorsement authorization. Check the flag before
// creating keys to avoid a failed authorization attempt on a provisioned host.
fn check_endorsement_auth(permanent: Option<u32>) -> eyre::Result<()> {
    let attributes =
        permanent.ok_or_else(|| eyre!("TPM did not report its permanent attributes"))?;
    ensure!(
        attributes & TPMA_PERMANENT_ENDORSEMENTAUTHSET == 0,
        "endorsement authorization has been changed, refusing to try an empty password"
    );
    Ok(())
}

fn checked_ak_name(tpm: &mut Tpm<'_>, ak_handle: KeyHandle) -> eyre::Result<TpmName> {
    let (ak_public, reported_name, _) =
        tpm.command("TPM2_ReadPublic (AK)", |ctx| ctx.read_public(ak_handle))?;
    let ak_public_area = ak_public
        .marshall()
        .wrap_err("could not marshal the attestation key public area")?;
    let ak_name = TpmName::from_public_area(&ak_public_area);
    ensure!(
        reported_name.value() == ak_name.as_ref(),
        "the TPM attestation key name does not match its public area"
    );

    Ok(ak_name)
}

fn read_ek_public(
    tpm: &mut Tpm<'_>,
    ek_handle: KeyHandle,
) -> eyre::Result<SubjectPublicKeyInfoDer<'static>> {
    // TPMT_PUBLIC encodes the default RSA exponent as zero. SPKI needs the actual value.
    const DEFAULT_RSA_EXPONENT: u32 = 65_537;

    let (ek_public, _, _) =
        tpm.command("TPM2_ReadPublic (EK)", |ctx| ctx.read_public(ek_handle))?;
    let Public::Rsa {
        unique, parameters, ..
    } = ek_public
    else {
        bail!("the TPM endorsement key is not RSA");
    };
    let exponent = match parameters.exponent() {
        RsaExponent::ZERO_EXPONENT => DEFAULT_RSA_EXPONENT,
        exponent => exponent.value(),
    };
    let ek_der = RsaPublicKey::new(
        BoxedUint::from_be_slice_vartime(unique.value()),
        BoxedUint::from(exponent),
    )
    .wrap_err("could not construct the RSA endorsement public key")?
    .to_public_key_der()
    .wrap_err("could not encode the endorsement key as DER SPKI")?;

    Ok(SubjectPublicKeyInfoDer::from(ek_der.into_vec()))
}

fn activate_credential(
    tpm: &mut Tpm<'_>,
    ak_handle: KeyHandle,
    ek_handle: KeyHandle,
    challenge: EncryptedCredential,
) -> eyre::Result<Digest> {
    let blob = IdObject::try_from(challenge.cred_blob.as_slice())
        .wrap_err("invalid credential blob from software MakeCredential")?;
    let secret = EncryptedSecret::try_from(challenge.encrypted_secret.as_slice())
        .wrap_err("invalid encrypted secret from software MakeCredential")?;
    // ActivateCredential needs separate authorization for the AK and the EK.
    // PolicySecret satisfies the standard RSA EK's endorsement policy.
    let ak_session = start_session(tpm, SessionType::Hmac)?;
    let ek_session = start_session(tpm, SessionType::Policy)?;
    let ek_policy = PolicySession::try_from(ek_session)
        .wrap_err("could not obtain the endorsement key policy session")?;
    tpm.command("TPM2_PolicySecret", |ctx| {
        ctx.execute_with_session(Some(ak_session), |ctx| {
            ctx.policy_secret(
                ek_policy,
                AuthHandle::Endorsement,
                Default::default(),
                Default::default(),
                Default::default(),
                None,
            )
        })
    })?;

    tpm.command("TPM2_ActivateCredential", |ctx| {
        ctx.execute_with_sessions((Some(ak_session), Some(ek_session), None), |ctx| {
            ctx.activate_credential(ak_handle, ek_handle, blob, secret)
        })
    })
}

fn start_session(tpm: &mut Tpm<'_>, kind: SessionType) -> eyre::Result<AuthSession> {
    tpm.command("TPM2_StartAuthSession", |ctx| {
        ctx.start_auth_session(
            None,
            None,
            None,
            kind,
            SymmetricDefinition::AES_128_CFB,
            HashingAlgorithm::Sha256,
        )
    })?
    .ok_or_else(|| eyre!("TPM did not return a {kind:?} session"))
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::{Fails, Yields};
    use carbide_test_support::scenarios;
    use tss_esapi::constants::tss::TPMA_PERMANENT_OWNERAUTHSET;

    use super::*;

    #[test]
    fn reports_stalled_cleanup_after_a_successful_command() -> eyre::Result<()> {
        let (release, blocked) = mpsc::channel::<()>();
        let result = CommandTimer::supervise(Duration::from_millis(100), move |timer| {
            timer.call("activation", || ())?;
            // Hold cleanup until the supervisor returns. Bound the wait even on regression.
            timer.call("cleanup", || blocked.recv_timeout(Duration::from_secs(2)))??;
            Ok(())
        });
        release.send(())?;
        let error = result.expect_err("cleanup must finish before reporting success");
        assert_eq!(error.to_string(), "cleanup timed out after 100ms");
        Ok(())
    }

    #[test]
    fn requires_default_endorsement_authorization() {
        scenarios!(run = |attrs| check_endorsement_auth(attrs).map_err(drop);
            "owner authorization is independent" {
                Some(0) => Yields(()),
                Some(TPMA_PERMANENT_OWNERAUTHSET) => Yields(()),
            }
            "do not guess the endorsement password" {
                Some(TPMA_PERMANENT_ENDORSEMENTAUTHSET) => Fails,
                None => Fails,
            }
        );
    }
}
