# Test keys for giong-web's `jwt` tests

Made with OpenSSL for `tests/jwt.rs` and nothing else: the private keys
(`*.pk8.pem`) sign the tokens the tests verify. They protect nothing; never
use them anywhere else.

```sh
openssl genpkey -algorithm ed25519 -out ed25519.pk8.pem
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out p256.pk8.pem
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-384 -out p384.pk8.pem
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out rsa2048.pk8.pem
openssl pkey -in <key>.pk8.pem -pubout -out <key>.pub.pem
openssl rsa -in rsa2048.pk8.pem -RSAPublicKey_out -out rsa2048.pkcs1.pem
# Keys the tests expect to be refused: too short, and a curve not supported.
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:1024 | openssl pkey -pubout -out rsa1024.pub.pem
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-521 | openssl pkey -pubout -out p521.pub.pem
```
