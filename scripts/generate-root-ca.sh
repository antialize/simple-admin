#!/bin/bash
# Generate a new root CA, and an intermediate signing CA for the simpleadmin server.
#
# Usage: scripts/generate-root-ca.sh [ORGANIZATION]
#
# Everything is written to a new directory in /dev/shm, so it is gone after a reboot:
#
#   root.key     Encrypted with the printed password. Store offline, never on a server
#   root.crt     First caCrt2 in config.json, and caCrt after the swap
#   signing.crt  First signingCrt2 in config.json, and signingCrt after the swap
#   signing.key  signingKey in config.json after the swap. NOT encrypted
#
# tmpfs can be swapped to disk, so the root key is only ever written encrypted, and
# the password is only passed through pipes.
set -euo pipefail
umask 077

org=${1:-Scalgo}
year=$(date +%Y)
root_days=7300
signing_days=3650

if [[ ! $org =~ ^[A-Za-z0-9\ ._-]+$ ]]; then
    echo "Unsupported characters in organization: $org" >&2
    exit 1
fi
for cmd in openssl pwgen; do
    if ! command -v "$cmd" >/dev/null; then
        echo "Missing command: $cmd" >&2
        exit 1
    fi
done
if [[ $(stat -f -c %T /dev/shm) != tmpfs ]]; then
    echo "/dev/shm is not a tmpfs" >&2
    exit 1
fi

dir=$(mktemp -d /dev/shm/sadmin-ca.XXXXXXXX)
trap 'rm -rf -- "$dir"' EXIT
cd "$dir"

password=$(pwgen -sn 64 1)
if [[ ${#password} != 64 ]]; then
    echo "pwgen did not generate a password" >&2
    exit 1
fi

cat >root.cnf <<EOT
[req]
prompt = no
distinguished_name = dn
x509_extensions = v3_ca
[dn]
O = $org
CN = $org sadmin root $year
[v3_ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
EOT

cat >signing.cnf <<EOT
[req]
prompt = no
distinguished_name = dn
[dn]
O = $org
CN = $org sadmin signing $year
[v3_signing]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
EOT

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-384 \
    -aes256 -pass fd:3 -out root.key 3< <(printf '%s\n' "$password")
openssl req -x509 -new -key root.key -passin fd:3 -sha384 -days "$root_days" \
    -config root.cnf -out root.crt 3< <(printf '%s\n' "$password")

openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-384 -out signing.key
openssl req -new -key signing.key -config signing.cnf -out signing.csr
openssl x509 -req -in signing.csr -CA root.crt -CAkey root.key -passin fd:3 \
    -CAcreateserial -sha384 -days "$signing_days" \
    -extfile signing.cnf -extensions v3_signing -out signing.crt \
    3< <(printf '%s\n' "$password")

openssl verify -x509_strict -CAfile root.crt signing.crt >/dev/null
rm -f root.cnf root.srl signing.cnf signing.csr
trap - EXIT

echo
for crt in root.crt signing.crt; do
    openssl x509 -in "$crt" -noout -subject -enddate -fingerprint -sha256
    echo
done
cat <<EOT
Files:             $dir
Root key password: $password

Store root.key and the password separately, then remove the directory:
  rm -r $dir
EOT
