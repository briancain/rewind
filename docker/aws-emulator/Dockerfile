# AWS Emulator for the Rust integration tests (scripts/test-emulator.sh). AWS publishes no image,
# only Linux packages, so this installs one pinned release. The emulator ships many releases a day,
# and a pin keeps a test run reproducible.
FROM public.ecr.aws/amazonlinux/amazonlinux:2023-minimal
ARG EMULATOR_VERSION=1.0.1506
# The signing key's fingerprint, checked before the package is trusted.
ARG EMULATOR_KEY_FINGERPRINT=98BCF336A3BE53B734E967C52E5BF49BD940F624
RUN set -eu; \
    base=https://downloads.aws.com/aws-emulator/packages/aws-emulator/LTS; \
    pkg="aws-emulator-${EMULATOR_VERSION}-1-$(uname -m).rpm"; \
    cd /tmp; \
    curl -fsSLO "$base/$pkg"; \
    curl -fsSLO "$base/$pkg.sig"; \
    curl -fsSLo key.asc https://downloads.aws.com/keys/gpg/current.asc; \
    # A keyring file rather than an import: the minimal image has no gpg-agent to import with.
    gpg --dearmor < key.asc > key.gpg; \
    export GNUPGHOME=/tmp/gnupg; mkdir -m 700 "$GNUPGHOME"; \
    # Require a signature made by the pinned key, not just a good one from any key in the file
    # (VALIDSIG's last field is the primary key's fingerprint).
    gpg --batch --status-fd 1 --no-default-keyring --keyring /tmp/key.gpg --verify "$pkg.sig" "$pkg" \
      | grep -E "^\[GNUPG:\] VALIDSIG .* ${EMULATOR_KEY_FINGERPRINT}\$" > /dev/null; \
    rpm -i "$pkg"; \
    rm -rf /tmp/*; \
    mkdir -p /home/emulator && chown 1000 /home/emulator
USER 1000
# Inside the container the emulator must listen on every address so the port can be published;
# the run command publishes it on 127.0.0.1 only.
ENV HOME=/home/emulator EMULATOR_BIND_ADDRESS=0.0.0.0
ENTRYPOINT ["aws-emulator"]
