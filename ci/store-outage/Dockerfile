# A machine for one etcd member or one API: the binaries come in as a mount.
ARG BASE=ubuntu:24.04
FROM ${BASE}
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates curl iproute2 python3 \
  && rm -rf /var/lib/apt/lists/*
