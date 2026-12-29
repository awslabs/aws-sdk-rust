/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! System OpenSSL crypto backend.
//!
//! SigV4 needs SHA-256 and HMAC-SHA256; SigV4a adds ECDSA-P256 signing and one block of the
//! SP 800-108 counter-mode KDF.

use super::SHA256_OUTPUT_SIZE;
#[cfg(feature = "sigv4a")]
use crypto_bigint::{CtLt, Encoding, U256};
use openssl::{
    hash::{hash, Hasher, MessageDigest},
    pkey::{PKey, Private},
    sign::Signer,
};
#[cfg(feature = "sigv4a")]
use zeroize::Zeroizing;

/// HMAC-SHA256, computed in one or more `update` steps.
pub(crate) struct HmacSha256 {
    key: PKey<Private>,
    data: Vec<u8>,
}

impl HmacSha256 {
    pub(crate) fn new(key: &[u8]) -> Result<Self, super::Error> {
        // Defensive: no SigV4 key is empty -- they are `AWS4` + the secret, or a 32-byte tag from
        // the step before -- but OpenSSL's key import rejects an empty key where RustCrypto
        // accepts one, and a single zero byte is the same thing after RFC 2104 block padding.
        let key = if key.is_empty() { &[0u8][..] } else { key };
        let key = PKey::hmac(key)?;
        Ok(Self {
            key,
            data: Vec::new(),
        })
    }

    /// Buffers rather than feeding a `Signer` as it goes: a `Signer` borrows its key, so holding
    /// one alongside the key in this struct would make it self-referential. What SigV4 HMACs is
    /// bounded and small -- the string-to-sign and the four key derivation steps -- so the buffer
    /// is too. Request payloads go through [`sha256`], which does not buffer.
    pub(crate) fn update(&mut self, data: &[u8]) {
        self.data.extend_from_slice(data);
    }

    pub(crate) fn finalize(self) -> Result<[u8; SHA256_OUTPUT_SIZE], super::Error> {
        let mut signer = Signer::new(MessageDigest::sha256(), &self.key)?;
        signer.update(&self.data)?;
        let digest = signer.sign_to_vec()?;
        Ok(fixed_size(&digest))
    }
}

/// SHA-256, computed in one or more `update` steps.
pub(crate) struct Sha256Hasher(Hasher);

impl Sha256Hasher {
    pub(crate) fn new() -> Result<Self, super::Error> {
        Ok(Self(Hasher::new(MessageDigest::sha256())?))
    }

    pub(crate) fn update(&mut self, data: &[u8]) -> Result<(), super::Error> {
        Ok(self.0.update(data)?)
    }

    pub(crate) fn finalize(mut self) -> Result<[u8; SHA256_OUTPUT_SIZE], super::Error> {
        Ok(fixed_size(&self.0.finish()?))
    }
}

pub(crate) fn sha256(data: &[u8]) -> Result<[u8; SHA256_OUTPUT_SIZE], super::Error> {
    let digest = hash(MessageDigest::sha256(), data)?;
    Ok(fixed_size(&digest))
}

/// Copies a fixed-output OpenSSL digest into the crate's SHA-256 array type.
fn fixed_size(bytes: &[u8]) -> [u8; SHA256_OUTPUT_SIZE] {
    bytes
        .try_into()
        .expect("SHA-256 digests and HMAC-SHA256 tags are always 32 bytes")
}

/// One 256-bit block of the SP 800-108 counter-mode KDF with an HMAC-SHA256 PRF.
///
/// With the counter first, one block is HMAC(secret, [1]_32 || info), so build it from this
/// backend's own PRF. OpenSSL does implement this KDF -- `EVP_KDF` with the "KBKDF" name, which an
/// OpenSSL 3 FIPS provider offers as an approved algorithm -- but the `openssl` crate does not
/// expose it: its `kdf` module binds only `hkdf` and the `argon2` variants, so reaching KBKDF
/// would mean dropping to `openssl-sys` FFI. The consequence is narrow: every primitive still runs
/// inside the linked module, while the counter-mode construction around the PRF stays in Rust.
#[cfg(feature = "sigv4a")]
pub(crate) fn kdf_ctr_hmac_sha256(
    secret: &[u8],
    info: &[u8],
) -> Result<[u8; SHA256_OUTPUT_SIZE], super::Error> {
    let mut mac = HmacSha256::new(secret)?;
    mac.update(&1i32.to_be_bytes());
    mac.update(info);
    mac.finalize()
}

/// Signs `message` with `private_key` using ECDSA-P256-SHA256, returning a DER-encoded signature.
///
/// `private_key` is a big-endian P-256 private scalar, as produced by
/// [`crate::sign::v4a::generate_signing_key`].
///
/// The key is imported on every call, and the import costs at least a scalar multiplication: the
/// PKCS#8 below omits the public key, so the decoder derives it, and a FIPS provider runs a
/// pairwise consistency test on top of that. The AWS-LC backend records the same per-call cost,
/// and the same remedy -- caching a key pair per derived key -- applies here, which would also
/// move the pairwise test to once per credential.
///
/// # Panics
/// Panics if `private_key` is not 32 bytes, which is what the fixed DER lengths below are written
/// for. A scalar of the right length that is outside `[1, n-1]` comes back as an error instead.
#[cfg(feature = "sigv4a")]
pub(crate) fn ecdsa_p256_sha256_sign_der(
    private_key: &[u8],
    message: &[u8],
) -> Result<Vec<u8>, super::Error> {
    // OpenSSL's PKCS#8 decoder and ECDSA signer accept zero and out-of-range private scalars.
    // Apply the same range check the other backends apply, so no backend signs with one. They
    // reject by panicking, from inside `p256` or aws-lc-rs; this one has an error to return and
    // returns it, which the public `v4a::calculate_signature` turns back into a panic.
    let scalar = Zeroizing::new(U256::from_be_bytes(
        <[u8; SHA256_OUTPUT_SIZE]>::try_from(private_key)
            .expect("a P-256 private key is 32 bytes")
            .into(),
    ));
    let valid_scalar = scalar.is_nonzero() & scalar.ct_lt(&crate::sign::v4a::P256_ORDER);
    if !bool::from(valid_scalar) {
        return Err(super::Error::new(
            "P-256 private scalar must be in the range [1, n-1]",
        ));
    }

    let der = pkcs8_p256_private_key(private_key);
    let pkey = PKey::private_key_from_pkcs8(&der)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &pkey)?;
    signer.update(message)?;
    Ok(signer.sign_to_vec()?)
}

/// Wraps a raw P-256 private scalar in a PKCS#8 `PrivateKeyInfo`.
///
/// SigV4a's key derivation produces the scalar alone, and OpenSSL's `PKey` import wants a
/// structured key. PKCS#8 rather than `EcKey::from_private_components`: the latter builds a legacy
/// `EC_KEY`, which an OpenSSL 3 provider -- a FIPS one included -- only reaches through an
/// export-on-use bridge, whereas `private_key_from_pkcs8` decodes through the provider directly.
///
/// The inner SEC1 `ECPrivateKey` omits its optional `publicKey` field, which is deliberate: the
/// decoder derives the point, so there is nothing gained by computing it here to hand straight
/// back. Every field is fixed size for P-256, so this is a constant prefix around the scalar
/// rather than a general-purpose DER writer.
///
/// # Panics
/// Panics if `private_key` is not 32 bytes, which is what makes the fixed lengths below correct.
#[cfg(feature = "sigv4a")]
fn pkcs8_p256_private_key(private_key: &[u8]) -> Zeroizing<Vec<u8>> {
    /// Size in bytes of a P-256 private scalar, which the DER lengths below are written for.
    const P256_PRIVATE_KEY_SIZE: usize = 32;
    // SEQUENCE (65 bytes) {
    //   INTEGER 0,
    //   SEQUENCE (19 bytes) {
    //     OBJECT IDENTIFIER 1.2.840.10045.2.1 (ecPublicKey),
    //     OBJECT IDENTIFIER 1.2.840.10045.3.1.7 (prime256v1) },
    //   OCTET STRING (39 bytes) {
    //     SEQUENCE (37 bytes) { INTEGER 1, OCTET STRING (32 bytes) {
    const PREFIX: [u8; 35] = [
        0x30, 0x41, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02,
        0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x27, 0x30, 0x25,
        0x02, 0x01, 0x01, 0x04, 0x20,
    ];
    // The scalar closes every one of those: with `publicKey` omitted there is no suffix.

    assert_eq!(
        P256_PRIVATE_KEY_SIZE,
        private_key.len(),
        "a P-256 private key must be {P256_PRIVATE_KEY_SIZE} bytes"
    );

    let mut der = Zeroizing::new(Vec::with_capacity(PREFIX.len() + private_key.len()));
    der.extend_from_slice(&PREFIX);
    der.extend_from_slice(private_key);
    der
}

// Not gated on `sigv4a`: the HMAC test below covers the SigV4 path, and the leg that compiles this
// module without `sigv4a` is the only one that runs it.
#[cfg(test)]
mod tests {
    #[cfg(feature = "sigv4a")]
    use super::{ecdsa_p256_sha256_sign_der, kdf_ctr_hmac_sha256, SHA256_OUTPUT_SIZE};
    #[cfg(feature = "sigv4a")]
    use hex_literal::hex;

    #[cfg(feature = "sigv4a")]
    #[test]
    fn zero_scalar_is_an_error_not_a_panic() {
        assert!(ecdsa_p256_sha256_sign_der(&[0u8; SHA256_OUTPUT_SIZE], b"message").is_err());
    }

    #[cfg(feature = "sigv4a")]
    #[test]
    fn group_order_scalar_is_an_error_not_a_panic() {
        let scalar = hex!("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
        assert!(ecdsa_p256_sha256_sign_der(&scalar, b"message").is_err());
    }

    #[test]
    fn empty_hmac_key_still_works() {
        assert!(super::HmacSha256::new(&[]).is_ok());
    }

    // `finalize` is not reachable by the null-provider injection the signing tests use: a provider
    // that cannot serve HMAC fails at the `PKey::hmac` fetch in `new`, one line earlier, so those
    // tests would stay green if `finalize`'s `?`s became `expect`s. Reach it from the other side
    // instead, with a key OpenSSL imports happily but refuses to use with a named digest --
    // Ed25519, which `EVP_DigestSignInit` rejects when one is given.
    #[test]
    fn finalize_reports_an_unusable_key_as_an_error_not_a_panic() {
        let hmac = super::HmacSha256 {
            key: openssl::pkey::PKey::generate_ed25519().expect("generate an Ed25519 key"),
            data: b"message".to_vec(),
        };
        assert!(
            hmac.finalize().is_err(),
            "finalize must return the backend's error rather than unwrapping it"
        );
    }

    // `v4a::calculate_signature` left-pads a 24-to-32-byte key out to 32 bytes, so a scalar with
    // leading zero bytes is a shape this backend has to import, and the one where a fixed-length
    // encoding and a length-minimising one diverge. The DER above is fixed-length by construction,
    // so this is what holds it to that: the scalar goes in whole, zeros included, and the public
    // key OpenSSL derives from it is still the one `p256` derives.
    #[cfg(feature = "sigv4a")]
    #[test]
    fn leading_zero_scalar_imports_and_signs() {
        use p256::ecdsa::signature::Verifier;
        use p256::ecdsa::{DerSignature, SigningKey};

        let mut scalar = [0u8; SHA256_OUTPUT_SIZE];
        scalar[24..].copy_from_slice(&[0x11; 8]);
        let message = b"message";

        let signature = ecdsa_p256_sha256_sign_der(&scalar, message).unwrap();

        let verifying_key = *SigningKey::from_slice(&scalar)
            .expect("test scalar is a valid P-256 private key")
            .verifying_key();
        verifying_key
            .verify(
                message,
                &DerSignature::try_from(signature.as_slice())
                    .expect("signature must be DER encoded"),
            )
            .expect("signature must verify under the derived public key");
    }

    // Pins the wire format: a 32-bit big-endian counter of 1, placed before the fixed-info string.
    // That placement is what makes this backend agree with AWS-LC's KBKDF and with RustCrypto's
    // construction, so a regression here would silently derive a different signing key on this
    // backend alone.
    //
    // The expected value is a literal rather than a recomputed HMAC, so that it is an answer this
    // crate cannot move: recomputing it here from this module's own `HmacSha256`, over the same
    // two `update` calls the function makes, would only fail if someone changed the function and
    // forgot the test. Produced out of band, and agreed on by two implementations:
    //
    //   printf '\x00\x00\x00\x01AWS4-ECDSA-P256-SHA256\x00AKIDEXAMPLE\x01\x00\x00\x01\x00' \
    //     | openssl dgst -sha256 -mac HMAC \
    //         -macopt 'key:AWS4AwJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY'
    //
    // and Python's `hmac.new(secret, b'\x00\x00\x00\x01' + info, hashlib.sha256)`.
    #[cfg(feature = "sigv4a")]
    #[test]
    fn kdf_block_uses_a_32_bit_be_counter_first() {
        let secret = b"AWS4AwJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
        // Shaped like the fixed-info string the derivation builds: the algorithm label, a zero
        // byte, the access key, the candidate counter, then the output length in bits.
        let info = b"AWS4-ECDSA-P256-SHA256\x00AKIDEXAMPLE\x01\x00\x00\x01\x00";
        let expected = hex!("7efc8c0e65a324242818c5a50c891c6060b6a00717b7ba3cbe3c5d765be9259b");

        assert_eq!(
            hex::encode(expected),
            hex::encode(kdf_ctr_hmac_sha256(secret, info).unwrap()),
            "the counter-mode block must be HMAC(secret, [1]_32 || info)"
        );
    }
}
