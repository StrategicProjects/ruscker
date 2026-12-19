## Submission

An update of rusckersso, from 0.1.0 to 0.3.0. The version number follows
the packages for other languages that implement the same contract; there
was no 0.2.0 on CRAN.

New functions: `sso_sign_out_url()`, `sso_password_url()`,
`sso_recovery_url()`, `sso_access_request_url()`; `sso_start()` gains the
argument `prompt`. Nothing was removed or changed incompatibly. Six
co-authors were added to `Authors@R`.

## R CMD check results

0 errors | 0 warnings | 0 notes

## Notes for the reviewer

* The package signs people in to a web application through an OpenID
  Connect provider. `sso_start()` and `sso_finish()` need a live
  provider (and, for `sso_finish()`, the callback of a real sign-in),
  so their examples are wrapped in `\dontrun{}`. Every other exported
  function has runnable examples.
* The tests that talk to a provider are skipped unless the environment
  variable `RUSCKER_ISSUER` is set, so the checks on CRAN run offline.
  The remaining tests verify the signature and claim checks against
  tokens generated inside the test, with no network access.
* No cryptography is implemented in the package: signatures are
  verified by 'jose', random values come from 'openssl'.

## Downstream dependencies

None.
