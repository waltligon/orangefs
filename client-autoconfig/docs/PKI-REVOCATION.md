# Phase 0: pki-mode kid revocation

Question: does `RevokedKeyIDsFile` revocation also block pki-mode
user-certificate keys?

Live test on this VM, pki-mode `pvfs2-server` from `2.11-staging` plus a
throwaway slapd:

1. Two user certificates signed by the test CA both read and write.
2. The first user's OrangeFS kid (first 16 bytes of SHA-256 over the DER
   SubjectPublicKeyInfo) is appended to `RevokedKeyIDsFile`.
3. `SIGHUP` reloads the file. The server logs one newly revoked kid and
   purges cached entries for that kid.
4. The revoked user is denied immediately. The other user keeps working.
5. After a restart with the kid still in the file, the revoked user stays
   denied.

Result: **yes**. `PINT_sig_verify` checks the credential envelope kid
against the key ring revocation set even when the verifying key comes from
the user certificate. No `pvfs2-server` change was required.

Reproduce:

```
client-autoconfig/tests/pki-revoke-live.sh /opt/ofs-pki 3434 3435
```
