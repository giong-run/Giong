# ML-DSA test PKI

Made with OpenSSL 3.5.4 on 2026-12-04, valid for 100 years: a root
(ML-DSA-87), an intermediate (ML-DSA-65) it signed, and two leaves the
intermediate signed, both for `localhost`: `server` (ML-DSA-44, serverAuth)
and `client` (ML-DSA-65, clientAuth). The root's and the intermediate's keys
were thrown away. `message.sig` is the pure ML-DSA-44 signature of
`message.bin` by `server.key` with an empty context, as a TLS 1.3
CertificateVerify signs. The keys are for tests only.

```sh
openssl genpkey -algorithm ML-DSA-87 -out root.key
openssl req -x509 -new -key root.key -out root.pem -days 36500 \
  -subj "/CN=Giong test ML-DSA-87 root" \
  -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign"
openssl genpkey -algorithm ML-DSA-65 -out intermediate.key
openssl req -new -key intermediate.key -subj "/CN=Giong test ML-DSA-65 intermediate" -out i.csr
printf "basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign,cRLSign\n" > i.ext
openssl x509 -req -in i.csr -CA root.pem -CAkey root.key -CAcreateserial -days 36500 \
  -extfile i.ext -out intermediate.pem
# server: ML-DSA-44, serverAuth; client: ML-DSA-65, clientAuth
openssl genpkey -algorithm ML-DSA-44 -out server.key
openssl req -new -key server.key -subj "/CN=localhost" -out server.csr
printf "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost\n" > server.ext
openssl x509 -req -in server.csr -CA intermediate.pem -CAkey intermediate.key -CAcreateserial \
  -days 36500 -extfile server.ext -out server.pem
printf 'Giong ML-DSA test message' > message.bin
openssl pkeyutl -sign -inkey server.key -in message.bin -rawin -out message.sig
```
