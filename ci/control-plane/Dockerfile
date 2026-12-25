# A Debian control plane, as far as the deploy scripts look at one: systemd, ssh,
# the etcd of the distribution and units for Cloud's own programs.
FROM debian:trixie
RUN apt-get update \
  && apt-get install -y --no-install-recommends systemd systemd-sysv openssh-server \
       etcd-server etcd-client nftables iproute2 iputils-ping curl jq python3 ca-certificates \
  && systemctl disable etcd \
  && systemctl enable ssh \
  && rm -rf /var/lib/apt/lists/* /var/lib/etcd/default
COPY units/ /etc/systemd/system/
CMD ["/sbin/init"]
