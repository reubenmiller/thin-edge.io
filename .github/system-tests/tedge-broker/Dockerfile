# The system-test image (tests/images/debian-systemd) plus a bootstrap script
# that runs thin-edge.io as `tedge run all` with the embedded broker.
# Built by the build-workflow "test" job for the tedge-broker setup:
#   docker build -t debian-systemd-tedge-broker .github/system-tests/tedge-broker
ARG BASE_IMAGE=debian-systemd
FROM ${BASE_IMAGE}

COPY bootstrap-tedge-broker.sh /setup/bootstrap-tedge-broker.sh
RUN chmod 755 /setup/bootstrap-tedge-broker.sh
