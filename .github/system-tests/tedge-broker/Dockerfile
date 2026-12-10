# The system-test image (tests/images/debian-systemd) plus the bootstrap scripts
# of the tedge-broker setups:
# - bootstrap-tedge-broker.sh: thin-edge.io as `tedge run all` with the embedded broker
# - bootstrap-tedge-broker-dropin.sh: tedge-broker in place of mosquitto, the
#   components keeping their own services
# Built by the build-workflow "test" job for those setups:
#   docker build -t debian-systemd-tedge-broker .github/system-tests/tedge-broker
ARG BASE_IMAGE=debian-systemd
FROM ${BASE_IMAGE}

COPY bootstrap-tedge-broker.sh bootstrap-tedge-broker-dropin.sh /setup/
RUN chmod 755 /setup/bootstrap-tedge-broker.sh /setup/bootstrap-tedge-broker-dropin.sh
