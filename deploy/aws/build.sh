# Builds an EC2 worker AMI disk on Amazon Linux 2023. The deploy step prepends "#!/bin/bash"
# and injects IMAGE (worker image in ECR by digest), REGION, and /root/brender files at "#@values".
# The deploy step reads the last line written to the serial console.
off() { poweroff --force || true; sleep 60; echo o >/proc/sysrq-trigger; }
shutdown -P +60 || { off; exit 1; } # First: enforce a 60-minute builder shutdown timer.
#@values
set -euo pipefail
# Every exit path except success powers off after giving the deploy step time to read the console.
trap 'echo "brender-build: failed"; shutdown -P +2 || off' EXIT
exec >/dev/console 2>&1
export HOME=/root # cloud-init may omit HOME, and docker writes registry credentials under it.

# Every external artifact is pinned by version and verified by SHA-256.
release=2023.12.20261217 # Amazon Linux 2023 release; packages are signed by Amazon.
driver=580.196.07        # Bundled OptiX caches match this exact NVIDIA driver release.
driver_sha256=0aab0518db53cf73c412dc7f32bbc850ca95e839d8923d0de4bff42c1c9169ce
toolkit=1.17.8-1         # NVIDIA container toolkit; repository metadata verified with signer_sha256.
signer_sha256=c880576d6cf75a48e5027a871bac70fd0421ab07d2b55f30877b21f1c87959c9

dnf=(dnf --assumeyes "--releasever=$release")
build_tools=("kernel-devel-$(uname -r)" gcc make elfutils-libelf-devel awscli-2)
"${dnf[@]}" install "${build_tools[@]}" "kernel-modules-extra-$(uname -r)" docker

mkdir -p /root/build # Build on disk because /tmp is tmpfs and too small for driver compilation.
cd /root/build
curl --fail --silent --show-error --location --output driver.run \
  "https://us.download.nvidia.com/tesla/$driver/NVIDIA-Linux-x86_64-$driver.run"
echo "$driver_sha256  driver.run" | sha256sum --check --quiet
# The builder instance has no GPU, so install kernel modules without loading them.
TMPDIR=/root/build sh driver.run --silent --tmpdir=/root/build \
  --kernel-module-type=open --skip-module-load --no-x-check --no-nouveau-check
test -s /usr/share/nvidia/nvoptix.bin # OptiX denoiser binary mounted read-only into worker containers.
cd /root
rm -rf /root/build
printf 'blacklist nouveau\noptions nouveau modeset=0\n' >/etc/modprobe.d/brender.conf
echo nvidia_uvm >/etc/modules-load.d/brender.conf

curl --fail --silent --show-error --location --output nvidia.gpg \
  https://nvidia.github.io/libnvidia-container/gpgkey
echo "$signer_sha256  nvidia.gpg" | sha256sum --check --quiet
cat >/etc/yum.repos.d/brender-nvidia.repo <<'REPO'
[brender-nvidia]
name=nvidia-container-toolkit
baseurl=https://nvidia.github.io/libnvidia-container/stable/rpm/$basearch
repo_gpgcheck=1
gpgcheck=0
gpgkey=file:///root/nvidia.gpg
REPO
"${dnf[@]}" install "nvidia-container-toolkit-$toolkit" "nvidia-container-toolkit-base-$toolkit" \
  "libnvidia-container-tools-$toolkit" "libnvidia-container1-$toolkit"

systemctl enable --now docker.service
aws ecr get-login-password --region "$REGION" |
  docker login --username AWS --password-stdin "${IMAGE%%/*}"
docker pull "$IMAGE" # Pulled by digest so the AMI contains exact verified image bytes.
docker tag "$IMAGE" brender-worker:inside
docker rmi "$IMAGE"
docker logout "${IMAGE%%/*}"

# Verify that the worker container cannot reach EC2 metadata or the host under two independent
# controls (IMDSv2 hop limit = 1 and iptables firewall). The Rust worker image has no system Python,
# so run the probe scripts with Blender's bundled Python interpreter.
probe() {
  docker run --rm --dns 169.254.169.253 \
    --entrypoint /opt/blender/5.3/python/bin/python3.13 \
    brender-worker:inside -c "$1"
}
# 1. IMDSv2 hop limit: container must not receive any HTTP response from the metadata service.
probe "
import sys, urllib.error, urllib.request as web
ask = web.Request('http://169.254.169.254/latest/api/token', method='PUT',
                  headers={'X-aws-ec2-metadata-token-ttl-seconds': '60'})
try:
    web.urlopen(ask, timeout=5)
except urllib.error.HTTPError as err:
    sys.exit(f'metadata returned HTTP {err.code}')
except (TimeoutError, urllib.error.URLError):
    sys.exit(0)
sys.exit(1)
"
# 2. Firewall configured by brender-start: metadata service and Docker bridge host must time out
# while DNS resolution and public HTTPS endpoints remain reachable.
bash /root/brender/brender-start firewall
probe "
import socket, sys
for address in (('169.254.169.254', 80), ('172.17.0.1', 22)):
    try:
        socket.create_connection(address, timeout=5)
    except TimeoutError:
        continue
    except OSError:
        pass
    sys.exit(f'the container reaches {address}')
socket.create_connection(('public.ecr.aws', 443), timeout=10).close()
"

install -m 755 /root/brender/brender-start /usr/local/sbin/brender-start
install -m 644 /root/brender/brender-start.service /etc/systemd/system/brender-start.service
for unit in emergency rescue; do # Failed boots power off immediately instead of idling at a prompt.
  install -D -m 644 /root/brender/off.conf "/etc/systemd/system/$unit.service.d/brender.conf"
done
systemctl enable brender-start.service # Do not start now; it powers the instance off when done.

# Keep Docker container metadata (including environment variables and start token) in RAM only.
mkdir -p /var/lib/docker/containers
echo 'tmpfs /var/lib/docker/containers tmpfs mode=0700,nosuid,nodev 0 0' >>/etc/fstab

# Remove SSH, build tools, temporary files, and unneeded services. Disable cloud-init on disk
# rather than uninstalling it because cloud-init is running this script.
"${dnf[@]}" remove openssh-server "${build_tools[@]}"
touch /etc/cloud/cloud-init.disabled
systemctl mask auditd.service dnf-makecache.timer update-motd.service fstrim.timer \
  logrotate.timer getty@tty1.service serial-getty@ttyS0.service
rm -rf /root/brender /root/nvidia.gpg /root/.docker /etc/yum.repos.d/brender-nvidia.repo /var/cache/dnf

systemctl stop docker.socket docker.service
sync
trap - EXIT
echo "brender-build: done"
