These DER files are public, synthetic TLS test data for import-origin.test.
The TLS fixture serves with the test key. Git trusts the certificate through
the unit test's `http.sslCAInfo` setting, and the discovery probe uses it as an
explicit test root. Production source acquisition uses its normal TLS trust
and public-address validation.
