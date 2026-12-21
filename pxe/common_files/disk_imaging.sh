#!/bin/bash
#
# SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
# http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
#
file=
root_dev=
rootfs_uuid=
rootfs_label=
bootfs_uuid=
efifs_uuid=
efi_dev=
efi_label=
image_disk=
image_url=
image_sha=
image_auth_type=
image_auth_token=
insecure_tls=no
curl_args=()
distro_name=
distro_version=
distro_release=
installed_os_bootnum=
serial_port=
serial_port_num=
log_output=
forge_test_user=
forge_test_pass=
update_grub_template="yes"
update_grub_cfg="yes"

# Apply common curl options and TLS policy to all downloads.
function configure_curl_args() {
	curl_args=(--fail --retry 5 --retry-all-errors)
	if [ "$insecure_tls" == "yes" ]; then
		curl_args+=(-k)
		echo "WARNING: insecure_tls=yes disables HTTPS certificate verification" | tee "$log_output" >&2
	fi
}

# An HTTPS request must stay on HTTPS throughout its redirect chain.
function curl_download() {
	local request_url=$1
	shift
	local -a redirect_args=()
	if [[ "${request_url,,}" == https://* ]]; then
		redirect_args=(--proto-redir '=https')
	fi
	curl "${curl_args[@]}" "${redirect_args[@]}" "$@" "$request_url"
}

# Downloads the complete request URL to one caller-visible local filename while
# preserving each forwarded curl argument as a separate value.
function curl_url() {
	url=$1
	shift
	# Keep a distro-selected checksum filename; otherwise use only the
	# explicit URL path so query parameters cannot change the local name.
	if [ -z "$file" ]; then
		file=$(basename "${url%%\?*}")
	fi
	curl_download "$url" -L "$@" \
		--output "$file" 2>&1 | tee "$log_output"
	return "${PIPESTATUS[0]}"
}

# Announces the download without exposing URL queries, which may contain
# credentials, to stdout or the imaging log.
function announce_image_download() {
	echo "Downloading image" | tee "$log_output"
}

# build_image_auth_args populates the image_auth array with the curl arguments
# needed to authenticate the image download, or leaves it empty when
# image_auth_token is unset. Kept as an array, not a string, so the header
# value survives as a single argument instead of being word-split.
#
# The header is written to a 0600 temporary file and passed via curl's -K
# config-file flag, rather than -H on the command line, so the token does not
# appear in this process's argument list (visible to other local processes
# through /proc/<pid>/cmdline or ps). image_auth_header_file is left set so
# the caller can remove it once the download is done.
function build_image_auth_args() {
	image_auth=()
	image_auth_header_file=
	if [ -n "$image_auth_token" ]; then
		if [ -z "$image_auth_type" ]; then
			image_auth_type=Bearer
		fi

		# Escape curl's quoted config-value syntax (backslash first, so the
		# backslash this introduces for a literal quote is not itself
		# re-escaped).
		escaped_type=${image_auth_type//\\/\\\\}
		escaped_type=${escaped_type//\"/\\\"}
		escaped_token=${image_auth_token//\\/\\\\}
		escaped_token=${escaped_token//\"/\\\"}

		image_auth_header_file=$(mktemp) || return 1
		if ! chmod 600 "$image_auth_header_file" ||
			! printf 'header = "Authorization: %s %s"\n' "$escaped_type" "$escaped_token" \
				>"$image_auth_header_file"; then
			rm -f "$image_auth_header_file"
			image_auth_header_file=
			return 1
		fi
		image_auth=(-K "$image_auth_header_file")
	fi
}

function verify_sha() {
	local sha=$1 shasum

	if [[ $sha == sha256:* ]]; then
		sha=${sha#sha256:}
		if ! [[ $sha =~ ^[0-9A-Fa-f]{64}$ ]]; then
			echo "Invalid SHA-256 digest" | tee "$log_output"
			return 1
		fi
	fi
	local len=${#sha}
	if [ $len -eq 40 ]; then
		shasum=sha1sum
	elif [ $len -eq 64 ]; then
		shasum=sha256sum
	elif [ $len -eq 96 ]; then
		shasum=sha384sum
	elif [ $len -eq 128 ]; then
		shasum=sha512sum
	else
		echo "Unknown sha digest length" | tee $log_output
		return 1
	fi
	# Two spaces: Perl-based checkers reject a single-space check line.
	printf '%s  %s\n' "$sha" "$file" | $shasum --check - 2>&1 | tee $log_output
	return "${PIPESTATUS[1]}"
}

function find_efi_disk() {
	for disk in "$@"
	do
		if lsblk -nrpo PARTTYPE "$disk" | grep -Eqi '^(c12a7328-f81f-11d2-ba4b-00a0c93ec93b|0xef)$'; then
			echo "$disk"
			return 0
		fi
	done
	return 1
}

function find_bootdisk() {
	disks=$(lsblk -bdnpo NAME,SIZE,TYPE | awk '$3 == "disk" { print $1, $2 }' | sort -k2,2n -k1,1V)
	disk_names=$(echo "$disks" | awk 'NF { print $1 }' | sort -V)

	if [ "$image_disk" == "smallest" ]; then
		smallest_size=$(echo "$disks" | awk 'NR == 1 { print $2 }')
		candidate_disks=$(echo "$disks" | awk -v size="$smallest_size" '$2 == size { print $1 }' | sort -V)
		candidate_count=$(echo "$candidate_disks" | awk 'NF { count++ } END { print count + 0 }')

		selected_disk=
		if [ "$candidate_count" -gt 1 ]; then
			selected_disk=$(find_efi_disk $candidate_disks)
		fi
		if [ -z "$selected_disk" ]; then
			selected_disk=$(echo "$candidate_disks" | head -n 1)
		fi
		image_disk=$selected_disk
	else
		image_disk=$(find_efi_disk $disk_names)
		if [ -z "$image_disk" ]; then
			image_disk=$(echo "$disk_names" | grep -E '^/dev/(nvme[0-9]+n[0-9]+|[sv]d[a-z]+)$' | head -n 1)
		fi
	fi

	if [ -z "$image_disk" ]; then
		echo "Boot drive not detected or specified" | tee $log_output
		exit 1;
	fi
}

function get_distro_image() {
	arch=$(uname -m)
	if [ "$distro_name" == "ubuntu" ]; then
		if [ "$arch" == "x86_64" ]; then
			arch=amd64
		elif [ "$arch" == "aarch64" ]; then
			arch=arm64
		fi
		if [ "$distro_version" == "24.04" ]; then
			codename=noble
		elif [ "$distro_version" == "23.04" ]; then
			codename=lunar
		elif [ "$distro_version" == "22.10" ]; then
			codename=kinetic
		elif [ "$distro_version" == "22.04" ]; then
			codename=jammy
		elif [ "$distro_version" == "21.10" ]; then
			codename=impish
		elif [ "$distro_version" == "21.04" ]; then
			codename=hirsute
		elif [ "$distro_version" == "20.10" ]; then
			codename=groovy
		elif [ "$distro_version" == "20.04" ]; then
			codename=focal
		else
			echo "Ubuntu version $distro_version not supported" | tee $log_output
			exit 1;
		fi

		efi_label="UEFI"
		image_url=https://cloud-images.ubuntu.com/releases/$codename/release/ubuntu-$distro_version-server-cloudimg-$arch.img
		shaurl=https://cloud-images.ubuntu.com/releases/$codename/release/SHA256SUMS
	elif [ "$distro_name" == "debian" ]; then
		if [ "$arch" == "x86_64" ]; then
			arch=amd64
		elif [ "$arch" == "aarch64" ]; then
			arch=arm64
		fi
		if [ "$distro_version" == "10" ]; then
			codename=buster
		elif [ "$distro_version" == "11" ]; then
			codename=bullseye
		elif [ "$distro_version" == "12" ]; then
			codename=bookworm
		elif [ "$distro_version" == "sid" ]; then
			codename=sid
		else
			echo "Debian version $distro_version not supported" | tee $log_output
			exit 1;
		fi
		image_url=http://cdimage.debian.org/cdimage/cloud/$codename/daily/latest/debian-$distro_version-generic-$arch-daily.qcow2
		shaurl=http://cdimage.debian.org/cdimage/cloud/$codename/daily/latest/SHA512SUMS
	elif [ "$distro" == "centos" ]; then
		image_url=https://cloud.centos.org/centos/$distro_version-stream/$arch/images/CentOS-Stream-GenericCloud-$distro_version-latest.$arch.qcow2
		shaurl=https://cloud.centos.org/centos/$distro_version-stream/$arch/images/CentOS-Stream-GenericCloud-$distro_version-latest.$arch.SHA256SUM
	else
		echo "Distro $distro_name not supported" | tee $log_output
		exit 1;
	fi
	curl_download "$shaurl" -L --output shafile 2>&1 | tee "$log_output"
	if [ "${PIPESTATUS[0]}" -ne 0 ]; then
		echo "Failed to download checksum file from $shaurl" | tee "$log_output"
		return 1
	fi
	file=$(basename $image_url)
	image_sha=$(awk -v f="$file" '{n=$2; sub(/^\*/, "", n)} n==f {print $1; exit}' shafile)
	if [ -z "$image_sha" ]; then
		echo "Checksum for $file not found in $shaurl" | tee "$log_output"
		return 1
	fi
}

function add_cloud_init() {
	echo "fetching from cloud-init url: $cloud_init_url" | tee $log_output
	if [ -d /mnt/etc/cloud ]; then
		mkdir -p /mnt/etc/cloud/cloud.cfg.d
		echo "datasource_list: [ NoCloud, None ]" | tee /mnt/etc/cloud/cloud.cfg.d/98-forge-dslist.cfg
	fi
	seed_dir=/mnt/var/lib/cloud/seed/nocloud-net
	mkdir -p "$seed_dir"
	local cloud_init_file download_status
	for cloud_init_file in user-data meta-data network-config; do
		curl_download "${cloud_init_url%/}/$cloud_init_file" -L \
			--output "$seed_dir/$cloud_init_file" 2>&1 | tee "$log_output"
		download_status=${PIPESTATUS[0]}
		if [ "$download_status" -ne 0 ]; then
			if [ "$cloud_init_file" == "network-config" ]; then
				if ! rm -f -- "$seed_dir/$cloud_init_file"; then
					echo "Failed to remove incomplete cloud-init network-config" | tee "$log_output"
					return 1
				fi
				echo "Skipping optional cloud-init network-config: download failed (curl status $download_status)" | tee "$log_output"
				continue
			fi
			echo "Failed to download cloud-init $cloud_init_file" | tee "$log_output"
			return "$download_status"
		fi
	done
}

function disable_orphan_file() {
	# resize2fs before e2fsprogs 1.47.2 does not update the checksums of the
	# orphan file blocks it moves while growing the file system. Images built
	# with the orphan_file feature (e.g. Ubuntu 26.04) then fail to mount on
	# first boot with "orphan file block 0: bad checksum". orphan_file only
	# speeds up parallel unlink/truncate.
	# TODO: Remove once the qcow imager ships e2fsprogs >= 1.47.2
	if dumpe2fs -h "$root_dev" 2>/dev/null | grep '^Filesystem features:' | grep -qw orphan_file; then
		echo "Disabling orphan_file on $root_dev before resize" | tee $log_output
		tune2fs -O ^orphan_file "$root_dev" 2>&1 | tee $log_output
	fi
}

function expand_root_fs() {
	is_nvme=$(echo $root_dev | grep nvme)
	if [ ! -z "$is_nvme" ]; then
		part_num=$(echo $root_dev | cut -d'p' -f2)
		growpart "$image_disk" "$part_num" 2>&1 | tee $log_output
		partprobe $image_disk 2>&1 | tee $log_output
		udevadm trigger 2>&1 | tee $log_output
		disable_orphan_file
		resize2fs -fF "$root_dev" 2>&1 | tee $log_output
	fi
	# not handling lvm resize currently
}

function resolve_esp_partition() {
	# Find the ESP by its GPT partition type code (EF00), reading the GPT
	# directly via sgdisk rather than relying on blkid's label cache, which
	# can be stale right after a raw qemu-img write onto a previously-used
	# (reprovisioned) disk.
	disk=$1
	part_num=$(sgdisk -p "$disk" 2>/dev/null | awk '{for (i=1;i<=NF;i++) if ($i=="EF00") {print $1; exit}}')
	if [ -z "$part_num" ]; then
		return 1
	fi
	is_nvme=$(echo "$disk" | grep nvme)
	if [ ! -z "$is_nvme" ]; then
		echo "$disk"p"$part_num"
	else
		echo "$disk""$part_num"
	fi
}

function device_is_on_disk() {
	local device=$1
	local disk=$2
	local disk_maj_min
	local ancestor_output
	local -a physical_disks

	disk_maj_min=$(lsblk -dnro MAJ:MIN "$disk") || return 1
	if [ -z "$disk_maj_min" ]; then
		return 1
	fi

	ancestor_output=$(lsblk -snro MAJ:MIN,TYPE "$device") || return 1
	mapfile -t physical_disks < <(
		printf '%s\n' "$ancestor_output" |
			awk '$2 == "disk" { print $1 }' |
			sort -u
	)

	[ "${#physical_disks[@]}" -eq 1 ] &&
		[ "${physical_disks[0]}" == "$disk_maj_min" ]
}

function find_devices_by_identifier() {
	local identifier_type=$1
	local identifier=$2
	local -n devices_out=$3
	local blkid_diagnostics
	local blkid_output
	local blkid_status
	local blkid_stderr_file

	case "$identifier_type" in
		UUID|LABEL|PARTUUID|PARTLABEL)
			;;
		*)
			echo "Unsupported block device identifier type: $identifier_type" | tee "$log_output" >&2
			return 1
			;;
	esac

	devices_out=()
	blkid_stderr_file=$(mktemp) || return 1
	blkid_output=$(blkid -c /dev/null -t "$identifier_type=$identifier" -o device "${@:4}" 2>"$blkid_stderr_file")
	blkid_status=$?
	blkid_diagnostics=$(<"$blkid_stderr_file")
	rm -f "$blkid_stderr_file"

	case "$blkid_status" in
		0)
			if [ -z "$blkid_output" ]; then
				echo "blkid returned success without a device for $identifier_type=$identifier" | tee "$log_output" >&2
				return 1
			fi
			if [ ! -z "$blkid_diagnostics" ]; then
				echo "blkid warning while looking up $identifier_type=$identifier: $blkid_diagnostics" | tee "$log_output" >&2
			fi
			mapfile -t devices_out <<< "$blkid_output"
			;;
		2)
			# blkid uses status 2 for a token that was not found. Only accept
			# the silent, empty form as an expected no-match result.
			if [ ! -z "$blkid_output" ] || [ ! -z "$blkid_diagnostics" ]; then
				echo "blkid failed while looking up $identifier_type=$identifier: stdout=${blkid_output:-<empty>}; stderr=${blkid_diagnostics:-<empty>}" | tee "$log_output" >&2
				return 1
			fi
			;;
		*)
			echo "blkid failed while looking up $identifier_type=$identifier with status $blkid_status: stdout=${blkid_output:-<empty>}; stderr=${blkid_diagnostics:-<empty>}" | tee "$log_output" >&2
			return 1
			;;
	esac
}

function check_identifier_conflicts() {
	local identifier_type=$1
	local identifier=$2
	local disk=$3
	local -a matching_devices
	local match_device

	find_devices_by_identifier "$identifier_type" "$identifier" matching_devices || return 1
	for match_device in "${matching_devices[@]}"; do
		if ! device_is_on_disk "$match_device" "$disk"; then
			echo "Device $match_device with $identifier_type=$identifier is not exclusively backed by image disk $disk" | tee "$log_output" >&2
			return 1
		fi
	done

	return 0
}

function precheck_image_identifiers() {
	if [ ! -z "$rootfs_uuid" ]; then
		check_identifier_conflicts UUID "$rootfs_uuid" "$image_disk" || return 1
	elif [ ! -z "$rootfs_label" ]; then
		check_identifier_conflicts LABEL "$rootfs_label" "$image_disk" || return 1
	fi
	if [ ! -z "$bootfs_uuid" ]; then
		check_identifier_conflicts UUID "$bootfs_uuid" "$image_disk" || return 1
	fi
	if [ ! -z "$efifs_uuid" ]; then
		check_identifier_conflicts UUID "$efifs_uuid" "$image_disk" || return 1
	fi
}

function resolve_device_on_disk() {
	local identifier_type=$1
	local identifier=$2
	local disk=$3
	local -a matching_devices
	local match_count
	local match_device

	find_devices_by_identifier "$identifier_type" "$identifier" matching_devices || return 1
	match_count=${#matching_devices[@]}
	if [ "$match_count" -eq 0 ]; then
		echo "No device found with $identifier_type=$identifier" | tee "$log_output" >&2
		return 1
	fi
	if [ "$match_count" -ne 1 ]; then
		echo "Expected exactly one device with $identifier_type=$identifier, found $match_count: ${matching_devices[*]}" | tee "$log_output" >&2
		return 1
	fi

	match_device=${matching_devices[0]}
	if ! device_is_on_disk "$match_device" "$disk"; then
		echo "Device $match_device with $identifier_type=$identifier is not exclusively backed by image disk $disk" | tee "$log_output" >&2
		return 1
	fi

	echo "$match_device"
}

function get_root_dev() {
	if [ ! -z "$rootfs_uuid" ]; then
		root_dev=$(resolve_device_on_disk UUID "$rootfs_uuid" "$image_disk") || return 1
	elif [ ! -z "$rootfs_label" ]; then
		root_dev=$(resolve_device_on_disk LABEL "$rootfs_label" "$image_disk") || return 1
	else
		echo "rootfs_uuid not specified and rootfs_label not determined" | tee "$log_output"
		echo "skipping root device changes" | tee "$log_output"
	fi
	if [ ! -z "$efi_label" ]; then
		efi_dev=$(resolve_device_on_disk LABEL "$efi_label" "$image_disk") || efi_dev=
	fi
	if [ -z "$efi_dev" ] && [ ! -z "$image_disk" ]; then
		echo "EFI partition not found by label [$efi_label]; falling back to GPT partition type EF00 (EFI System Partition) on $image_disk" | tee "$log_output"
		efi_dev=$(resolve_esp_partition "$image_disk")
	fi
	return 0
}

function is_port_in_list() {
	my_test_port=$1
	my_port_list=$2
	my_serial_port=""

	for port in $my_port_list
	do
		if [ "$port" == "$my_test_port" ]; then
			my_serial_port=$port
			break
		fi
	done
	echo $my_serial_port
}

function get_serial_port() {
	serial_port=""
	candidate_serial_ports="ttyS0 ttyS1 ttyAMA0"
	working_serial_ports=""
	preferred_port_arm="ttyAMA0"
	preferred_port_lenovo_supermicro="ttyS1"
	default_port="ttyS0"
	my_arch=$(uname -m)

	# Only probe character devices so missing ports are not created as files.
	for test_port in $candidate_serial_ports
	do
		if [ -c "/dev/$test_port" ] && echo "" >"/dev/$test_port" 2>/dev/null; then
			working_serial_ports="$working_serial_ports $test_port"
		fi
	done
	working_serial_ports=$(echo "$working_serial_ports" | sed -e 's/^ *//g' -e 's/ *$//g')
	echo "Working serial ports = [${working_serial_ports}]"

	preferred_port=$default_port
	if [ "$my_arch" == "aarch64" ]; then
		preferred_port=$preferred_port_arm
	else
		if [ -f "/sys/class/dmi/id/sys_vendor" ]; then
			sys_vendor=$(</sys/class/dmi/id/sys_vendor)
			if [[ "$sys_vendor" =~ Lenovo || "$sys_vendor" =~ Supermicro ]]; then
				preferred_port=$preferred_port_lenovo_supermicro
			fi
		fi
	fi
	serial_port=$(is_port_in_list $preferred_port "$working_serial_ports")

	# If we couldn't find a preferred serial port, drop back to the first working one
	if [ "$serial_port" == "" ]; then
		serial_port=$(echo $working_serial_ports | awk '{print $1}')
		# If we still don't have one, default to console
		if [ "$serial_port" == "" ]; then
			serial_port="console"
		fi
	fi

	if [ "$serial_port" == "console" ]; then
		serial_port_num=0
	else
		serial_port_num=$(echo $serial_port | sed 's/[^0-9]//g' )
	fi

	log_output="/dev/$serial_port"
	echo "Using serial port: [$serial_port] ($serial_port_num)" | tee $log_output
}

function partition_on_disk() {
	local disk=$1
	local number=$2

	case "$disk" in
		*[0-9])
			echo "$disk"p"$number"
			;;
		*)
			echo "$disk$number"
			;;
	esac
}

function resolve_fstab_mount_device() {
	local mountpoint=$1
	local disk=$2
	local fstab=$3
	local spec
	local identifier_type
	local identifier

	if [ ! -f "$fstab" ]; then
		return 2
	fi
	spec=$(awk '$1 !~ /^#/ && NF >= 2 { mp = $2; if (length(mp) > 1) { sub(/\/+$/, "", mp) }; if (mp == mountpoint) { print $1; exit } }' mountpoint="$mountpoint" "$fstab")
	if [ -z "$spec" ]; then
		return 2
	fi
	case "$spec" in
		UUID=*|LABEL=*|PARTUUID=*|PARTLABEL=*)
			identifier_type=${spec%%=*}
			identifier=$(printf '%b' "${spec#*=}")
			;;
		/dev/disk/by-uuid/?*)
			# Resolve the identifier on the image disk, not through a host symlink.
			identifier_type=UUID
			identifier=${spec#/dev/disk/by-uuid/}
			;;
		*)
			echo "$fstab names $mountpoint by [$spec], which cannot be resolved on $disk; only UUID=, LABEL=, PARTUUID=, PARTLABEL= and /dev/disk/by-uuid/ sources are supported, set bootfs_uuid to select the partition explicitly" | tee "$log_output" >&2
			return 3
			;;
	esac
	resolve_device_on_disk "$identifier_type" "$identifier" "$disk"
}

function resolve_boot_partition() {
	local fstab=${1:-/mnt/etc/fstab}
	local fstab_status
	local fstab_spec

	boot_part=
	boot_part_source=
	if [ ! -z "$bootfs_uuid" ]; then
		boot_part=$(resolve_device_on_disk UUID "$bootfs_uuid" "$image_disk") || return 1
		boot_part_source=override
		echo "Resolved /boot from bootfs_uuid=$bootfs_uuid to $boot_part" | tee "$log_output"
		return 0
	fi

	fstab_spec=$(resolve_fstab_mount_device /boot "$image_disk" "$fstab")
	fstab_status=$?
	case "$fstab_status" in
		0)
			boot_part=$fstab_spec
			boot_part_source=fstab
			echo "Resolved /boot from $fstab to $boot_part" | tee "$log_output"
			return 0
			;;
		2)
			if [ -f "$fstab" ]; then
				echo "$fstab has no /boot entry; /boot stays on the root filesystem" | tee "$log_output"
				return 0
			fi
			;;
		*)
			return 1
			;;
	esac

	boot_part=$(partition_on_disk "$image_disk" 1)
	if [ "$boot_part" == "$root_dev" ]; then
		echo "No $fstab in the image and $boot_part is the root filesystem; /boot stays on it" | tee "$log_output"
		boot_part=
		return 0
	fi
	boot_part_source=default
	echo "No $fstab in the image; defaulting /boot to $boot_part" | tee "$log_output"
	return 0
}

function fstab_identifier() {
	case "$1" in
		UUID=*|LABEL=*|PARTUUID=*|PARTLABEL=*) printf '%s\n' "$1" ;;
		/dev/disk/by-uuid/?*) printf 'UUID=%s\n' "${1#/dev/disk/by-uuid/}" ;;
		*) return 1 ;;
	esac
}

# Resolve absolute symlinks against the guest root, including a missing final
# directory. The /./ prefix keeps a guest path named /mnt distinct from our /mnt.
function guest_realpath() {
	dpkg-realpath --root /mnt "/.$1"
}

# Ubuntu can mount /boot through a symlink in fstab. Follow the link inside
# the image so we update the same GRUB menu the guest will read on its next boot.
function guest_boot_target() {
	local guest_boot=$2 remaining="$1/" resolved= component link hops=0
	# Follow each link before handling the next "..", as the guest does.
	# Stop at /boot before reading a child from the root filesystem that
	# we're about to cover. This also handles an alias for /boot/efi.
	while [[ -n "$remaining" ]]; do
		component=${remaining%%/*}
		remaining=${remaining#*/}
		case "$component" in
			''|.) continue ;;
			..) resolved=${resolved%/*}; continue ;;
		esac
		[[ "${resolved:-/}" != "$guest_boot" ]] || return 1
		if [[ -L "/mnt$resolved/$component" ]]; then
			# A loop in another mount's path cannot name the guest's /boot.
			(( ++hops <= 40 )) || return 1
			link=$(readlink -- "/mnt$resolved/$component") || return 2
			[[ "$link" != /* ]] || resolved=
			remaining="$link/$remaining"
		else
			resolved+="/$component"
		fi
	done
	[[ "${resolved:-/}" == "$guest_boot" ]]
}

function read_update_grub_fstab() {
	local fstab=$1 errors warnings status=0
	[[ -f "$fstab" ]] || return 0
	errors=$(mktemp) || return 1
	findmnt --fstab --tab-file "$fstab" --nocanonicalize --raw --noheadings --vfs-all \
		--output TARGET,SOURCE,FSTYPE,VFS-OPTIONS,OPTIONS 2>"$errors" || status=$?
	warnings=$(<"$errors")
	rm -f "$errors"
	# A mixed fstab can return valid rows and a parse error together.
	# An empty or comment-only file has no rows and findmnt exits with 1.
	if [[ -z "$warnings" ]]; then
		[[ "$status" == 0 ]] && return 0
		if [[ "$status" == 1 ]] && awk 'NF && $1 !~ /^#/ { exit 1 }' "$fstab"; then return 0; fi
	fi
	echo "Cannot read boot mount declarations from $fstab (findmnt status $status) $warnings" | tee "$log_output" >&2
	return 1
}

# Compare adjacent effective kernel flags in any order. A filesystem option
# or an overridden flag ends the group, since its position can matter to mount.
function boot_option_key() {
	local options=$1 flags=$2 option group=0
	local -a fields key=()
	# A quoted value can contain commas. Keep the full spelling in that case.
	if [[ "$options" == *\"* || "$options" == *\\* ]]; then
		printf 'literal %s\n' "$options"
		return
	fi
	IFS=, read -r -a fields <<< "$options"
	for option in "${fields[@]}"; do
		[[ "$option" != defaults ]] || continue
		key+=("$group $option")
		case "$option" in
			ro|rw|suid|nosuid|dev|nodev|exec|noexec|sync|async|dirsync|atime|noatime|diratime|nodiratime|relatime|strictatime|lazytime|nolazytime)
				[[ ",$flags," == *",$option,"* ]] && continue ;;
		esac
		((group += 1))
	done
	# For plain flags findmnt already reports the effective defaults. Other
	# options, including shared and private, have to stay in guest order.
	[[ "$group" -gt 0 ]] || return 0
	printf '%s\n' "${key[@]}" | LC_ALL=C sort -u
}

function select_update_grub_boot() {
	local rows target spec fs_type options identifier device first_target= guest_boot
	local vfs_flags selected_flags= option_key first_key= selected_number declared_number
	local -a matches
	guest_boot=$(guest_realpath /boot) || return 1
	guest_fstab=$(guest_realpath /etc/fstab) || return 1
	guest_fstab="/mnt$guest_fstab"
	if [[ -n "$bootfs_uuid" ]]; then
		boot_part=$(resolve_device_on_disk UUID "$bootfs_uuid" "$image_disk") || return 1
	fi
	rows=$(read_update_grub_fstab "$guest_fstab") || return 1
	while read -r target spec fs_type vfs_flags options; do
		[[ "$target" == /* ]] || continue
		# findmnt raw output hex-escapes whitespace and literal backslashes.
		printf -v target '%b' "$target"
		guest_boot_target "$target" "$guest_boot" || {
			[[ $? -eq 1 ]] || return 1
			[[ "$target" == / ]] || other_fstab_targets+=("$target")
			continue
		}
		printf -v spec '%b' "$spec"
		printf -v fs_type '%b' "${fs_type:-auto}"
		if [[ -n "$bootfs_uuid" ]]; then
			# Only borrow mount options from a row for the selected device.
			if identifier=$(fstab_identifier "$spec"); then
				find_devices_by_identifier "${identifier%%=*}" "${identifier#*=}" matches "$boot_part" || return 1
				[[ ${#matches[@]} -gt 0 ]] || continue
			else
				[[ "$spec" == /dev/* ]] || continue
				if [[ ! -b "$spec" ]]; then
					echo "Cannot tell whether guest /boot source [$spec] in $guest_fstab names $boot_part. Use a filesystem UUID for the guest boot entry." | tee "$log_output" >&2
					return 1
				fi
				declared_number=$(stat -Lc '%r' -- "$spec") || return 1
				selected_number=$(stat -Lc '%r' -- "$boot_part") || return 1
				[[ "$declared_number" == "$selected_number" ]] || continue
			fi
			device=$boot_part
		else
			identifier=$(fstab_identifier "$spec") || {
				echo "$guest_fstab names guest /boot by [$spec]. Set bootfs_uuid to select a device on $image_disk." | tee "$log_output" >&2
				return 1
			}
			device=$(resolve_device_on_disk "${identifier%%=*}" "${identifier#*=}" "$image_disk") || return 1
		fi
		option_key=$(boot_option_key "${options:-defaults}" "$vfs_flags") || return 1
		printf -v options '%b' "${options:-defaults}"
		# Two names for the same mount are fine. If the rows disagree,
		# picking the first one could update a menu the guest never boots.
		if [[ -n "$first_target" ]]; then
			if [[ ( "$device" == "$boot_part" || "$device" -ef "$boot_part" ) && "$fs_type" == "$boot_type" &&
				( "$options" == "$boot_options" || ( "$vfs_flags" == "$selected_flags" && "$option_key" == "$first_key" ) ) ]]; then
				continue
			fi
			echo "Conflicting guest /boot declarations in $guest_fstab: $first_target ($boot_part $boot_type $boot_options) and $target ($device $fs_type $options). Check the boot device and mount options." | tee "$log_output" >&2
			return 1
		fi
		first_target=$target boot_part=$device boot_type=$fs_type boot_options=$options
		first_key=$option_key
		selected_flags=$vfs_flags
	done <<< "$rows"
	# Keep the guest's read-only mount. Tell the operator why we can't update
	# the menu while its EFI boot order is still untouched.
	if [[ ",$selected_flags," == *,ro,* ]]; then
		echo "Guest /boot is read-only in $guest_fstab ($first_target, $boot_part). update-grub needs a writable boot filesystem." | tee "$log_output" >&2
		return 1
	fi
	if [[ -z "$first_target" && -n "$boot_part" && "$boot_part" -ef "$root_dev" ]]; then
		boot_part=
	fi
	if [[ -n "$boot_part" ]]; then
		echo "Selected $boot_part for guest /boot (fstab target ${first_target:-none}, options ${boot_options:-defaults})" | tee "$log_output"
	fi
}

function mount_boot_for_update_grub() {
	[[ -n "$boot_part" ]] || return 0
	local -a mount_args=(-- "$boot_part" /boot)
	if [[ -n "$boot_type" ]]; then
		mount_args=(-t "$boot_type" -o "$boot_options" "${mount_args[@]}")
	fi
	chroot /mnt mkdir -p /boot || return 1
	local guest_boot mountpoint_status=0 mount_status
	guest_boot=$(guest_realpath /boot) || return 1
	# Older Ubuntu guests use the same exit code for an ordinary directory
	# and a lookup error. The imager's mountpoint can tell them apart.
	mountpoint -q -- "/mnt$guest_boot" || mountpoint_status=$?
	case "$mountpoint_status" in
		0)
			echo "Guest /boot is already mounted. Cannot take ownership of the boot mount." | tee "$log_output" >&2
			return 1 ;;
		32) ;; # mountpoint reports 32 for a directory that is not a mountpoint.
		*)
			echo "Cannot check the existing mount at guest /boot" | tee "$log_output" >&2
			return 1 ;;
	esac
	chroot /mnt mount "${mount_args[@]}" 2>&1 | tee "$log_output"
	mount_status=${PIPESTATUS[0]}
	# With nofail, mount can succeed without attaching anything. A kernel
	# match proves we attached the selected device and now own its cleanup.
	if chroot /mnt findmnt --kernel --mountpoint /boot --source "$boot_part" --noheadings >/dev/null; then
		update_grub_boot_mounted=yes
		[[ "$mount_status" -eq 0 ]] && return 0
	elif mountpoint -q -- "/mnt$guest_boot"; then
		update_grub_boot_mounted=yes
	fi
	if [[ "$mount_status" -ne 0 ]]; then
		echo "Failed to mount $boot_part on guest /boot" | tee "$log_output" >&2
		return 1
	fi
	echo "Expected $boot_part to be mounted at guest /boot" | tee "$log_output" >&2
	return 1
}

function check_update_grub_menu_mount() {
	[[ ${#other_fstab_targets[@]} -gt 0 ]] || return 0
	local menu_dir target resolved traversal
	menu_dir=$(guest_realpath /boot/grub) || return 1
	# Check after mounting /boot so links point where the guest sees them.
	# If the menu lives on another mount, update-grub would write underneath
	# it and report success while the guest still boots with the old menu.
	for target in "${other_fstab_targets[@]}"; do
		resolved=$(guest_realpath "$target" 2>/dev/null) || continue
		if [[ "$resolved" == "$menu_dir" && "$resolved" != / ]]; then
			# The guest must reach a directory before it can walk back out
			# through "..". The mountpoint itself can still be missing.
			traversal="$target/"
			if [[ "$traversal" == */../* ]] && ! chroot /mnt test -d "${traversal%/../*}/."; then
				continue
			fi
			echo "Guest fstab declares a separate /boot/grub mount ($target). The imager cannot update the menu on that mount. Use an image with the GRUB menu on the selected boot filesystem." | tee "$log_output" >&2
			return 1
		fi
	done
	return 0
}

function unmount_grub_esp() {
	umount "$1" 2>&1 | tee "$log_output"
	return "${PIPESTATUS[0]}"
}

function modify_grub_cfg() {
	local efi_status
	local grub_cfg_status
	local update_grub_boot_mounted= boot_umount_status=0 esp_umount_status=0
	local boot_part= boot_part_source= boot_type= boot_options= guest_fstab=
	local efi_mountpoint=/mnt/boot/efi grub2=
	local -a other_fstab_targets=()

	efi_mounted=
	if [[ -f /mnt/usr/sbin/grub2-mkconfig ]]; then
		grub2=yes
	elif chroot /mnt /bin/sh -c 'command -v update-grub' >/dev/null 2>&1; then
		select_update_grub_boot || return 1
	fi
	if [[ ! -d /mnt/boot/grub && -z "$boot_part" ]]; then
		# Keep the partition-1 fallback for an image with no guest fstab.
		# A guest fstab we already read can deliberately leave /boot on root.
		if [[ -z "$guest_fstab" || ( ! -f "$guest_fstab" && -z "$bootfs_uuid" ) ]]; then
			resolve_boot_partition "${guest_fstab:-/mnt/etc/fstab}" || return 1
		fi

		if [ ! -z "$boot_part" ]; then
			if [ ! -b "$boot_part" ]; then
				# This is not error, as CentOS, for example, does not have dedicated /boot partition
				echo "Boot partition $boot_part not found or is not a block device" | tee $log_output
			else
				mount "$boot_part" /mnt/boot 2>&1 | tee "$log_output"
				if [ "${PIPESTATUS[0]}" -eq 0 ]; then
					[[ -z "$guest_fstab" ]] || update_grub_boot_mounted=yes
				elif [ "$boot_part_source" != "default" ]; then
					echo "Failed to mount $boot_part on /mnt/boot" | tee "$log_output" >&2
					return 1
				fi
			fi
		fi
		# we want to mount efi now as it can contain uefi grub.cfg
		if ! check_update_grub_menu_mount || ! mount_efi; then
			if [[ $(grep '\/mnt\/boot' /proc/mounts) ]]; then
				umount /mnt/boot || boot_umount_status=$?
			fi
			[[ -z "$guest_fstab" || "$boot_umount_status" -eq 0 ]] || return "$boot_umount_status"
			return 1
		fi
		efi_mounted=true
		grub_cfg=
		if [ -f "/mnt/boot/grub/grub.cfg" ]; then
			grub_cfg="/mnt/boot/grub/grub.cfg"
		elif [ -f "/mnt/boot/grub.cfg" ]; then
			grub_cfg="/mnt/boot/grub.cfg"
		elif [ -f "/mnt/boot/grub2/grub.cfg" ]; then
			grub_cfg="/mnt/boot/grub2/grub.cfg"
		else
			grub_cfg=$(find /mnt/boot -name grub.cfg -print -quit)
		fi
		if [ -z "$grub_cfg" ]; then
			echo "grub.cfg not found" | tee $log_output
			unmount_grub_esp "$efi_mountpoint" || esp_umount_status=$?
			if mountpoint -q /mnt/boot; then
				umount /mnt/boot 2>&1 | tee "$log_output"
				boot_umount_status=${PIPESTATUS[0]}
			fi
			if [[ -n "$guest_fstab" ]]; then
				[[ "$esp_umount_status" -eq 0 ]] || return "$esp_umount_status"
				return "$boot_umount_status"
			fi
			return 0
		fi
	fi
	mount -o bind /dev /mnt/dev
	mount -o bind /proc /mnt/proc
	mount -o bind /sys /mnt/sys
	echo "Updating grub configuration" | tee $log_output
	if [ -z "$efi_mounted" ]; then
		if ! mount_boot_for_update_grub || ! check_update_grub_menu_mount || ! mount_efi; then
			if [ -n "$update_grub_boot_mounted" ]; then
				chroot /mnt umount /boot || boot_umount_status=$?
			fi
			umount /mnt/sys
			umount /mnt/proc
			umount /mnt/dev
			if [[ -z "$guest_fstab" && $(grep '\/mnt\/boot' /proc/mounts) ]]; then
				umount /mnt/boot
			fi
			[[ "$boot_umount_status" -eq 0 ]] || return "$boot_umount_status"
			return 1
		fi
	fi
	if [[ -n "$grub2" ]]; then
		is_bls=$(chroot /mnt /bin/sh -c "grub2-mkconfig --help" | grep "\-\-update-bls-cmdline")
		grub_bls_cmd=
		if [ ! -z "$is_bls" ]; then
			grub_bls_cmd="--update-bls-cmdline"
		fi
		chroot /mnt /bin/sh -c "grub2-mkconfig $grub_bls_cmd -o ${grub_cfg#'/mnt'}" 2>&1 | tee $log_output
		grub_cfg_status=${PIPESTATUS[0]}
	elif [[ -n "$guest_fstab" ]]; then
		chroot /mnt /bin/sh -c update-grub 2>&1 | tee $log_output
		grub_cfg_status=${PIPESTATUS[0]}
	else
		echo "Cannot run update-grub in the guest" | tee "$log_output" >&2
		grub_cfg_status=127
	fi
	efi_status=0
	if [[ -n "$grub2" || "$grub_cfg_status" -eq 0 ]]; then
		create_efi_boot_entry "$efi_mountpoint"
		efi_status=$?
		if [ "$efi_status" -eq 0 ]; then
			set_boot_order
			efi_status=$?
		fi
	fi
	unmount_grub_esp "$efi_mountpoint" || esp_umount_status=$?
	if [ -n "$update_grub_boot_mounted" ]; then
		chroot /mnt umount /boot || boot_umount_status=$?
	fi
	umount /mnt/sys
	umount /mnt/proc
	umount /mnt/dev
	if [[ ( -n "$efi_mounted" || -z "$guest_fstab" ) && -z "$update_grub_boot_mounted" && $(grep '\/mnt\/boot' /proc/mounts) ]]; then
		umount /mnt/boot
	fi
	if [ "$grub_cfg_status" -ne 0 ]; then
		return "$grub_cfg_status"
	fi
	if [ "$efi_status" -ne 0 ]; then
		return "$efi_status"
	fi
	if [[ -n "$guest_fstab" && "$esp_umount_status" -ne 0 ]]; then
		return "$esp_umount_status"
	fi
	return "$boot_umount_status"
}

function get_part_num() {
	dev=$1
	is_nvme=$(echo $dev | grep nvme)
	if [ ! -z "$is_nvme" ]; then
		echo $dev | sed -E 's/.*p([0-9]+)$/\1/'
	else
		echo $dev | sed -E 's/.*[^0-9]([0-9]+)$/\1/'
	fi
}

function efi_boot_entries() {
	# Always pass -v. efibootmgr >= 18 prints the HD(...)/File(...) device
	# path unconditionally, but <= 17 only prints it under -v, and every
	# match below depends on that path being present. The extra "dp:"/"data:"
	# hexdump lines -v adds are indented, so they never match the
	# "^Boot####" filter.
	efibootmgr -v | grep -E "^Boot[0-9A-Fa-f]{4}"
}

function is_network_entry() {
	# Classify from the device path first: PXE/HTTP boot options carry
	# MAC()/IPv4()/IPv6()/Uri() nodes regardless of how the firmware labels
	# them. Fall back to label keywords, because some firmware exposes its
	# native network boot options as an opaque VenHw() path with nothing but
	# the label to go on, e.g. on Dell:
	#   Boot0001* NIC in Slot 7 Port 1 Partition 1	VenHw(986d1755-...)
	# Neither test alone covers both; Supermicro/NVIDIA boards label theirs
	# "UEFI PXEv4 (MAC:...)" / "UEFI HTTPv4 (MAC:...)" and match on both.
	case "$1" in
		*mac\(*|*ipv4\(*|*ipv6\(*|*uri\(*) return 0 ;;
		*pxe*|*http*|*nic*|*network*|*ethernet*) return 0 ;;
	esac
	return 1
}

function efi_entry_label() {
	# Strip the "Boot####[*]" prefix and any device path that follows, leaving
	# just the description. efibootmgr separates the two with a tab.
	printf '%s' "$1" | sed -E 's/^Boot[0-9A-Fa-f]{4}\*?[[:space:]]*//' | cut -d'	' -f1
}

function create_efi_boot_entry() {
	local esp=${1:-/mnt/boot/efi}
	local efi_create_status
	local efi_list_status

	if ! command -v efibootmgr >/dev/null 2>&1; then
		echo "efibootmgr not available, skipping EFI boot entry creation" | tee $log_output
		return 0
	fi
	if [ -z "$efi_dev" ]; then
		echo "EFI device not resolved, skipping EFI boot entry creation" | tee $log_output
		return 0
	fi

	shim_arch=
	boot_csv_name=
	efi_arch=$(uname -m)
	if [ "$efi_arch" == "x86_64" ]; then
		shim_arch="x64"
		boot_csv_name="BOOTX64.CSV"
	elif [ "$efi_arch" == "aarch64" ]; then
		shim_arch="aa64"
		boot_csv_name="BOOTAA64.CSV"
	else
		echo "Unsupported arch $efi_arch for EFI boot entry creation" | tee $log_output
		return 0
	fi

	# Discover the installed bootloader directly from the ESP rather than
	# assuming a path derived from distro_name, which is not always set
	# (e.g. when the image is provisioned via a raw image_url instead of
	# image_distro_name/image_distro_version on the kernel cmdline).
	# Sort rather than taking whatever the filesystem yields first: an ESP
	# reprovisioned over a different distro can hold more than one shim (e.g.
	# a leftover EFI/dgx alongside the new EFI/ubuntu), and -print -quit
	# would pick between them nondeterministically. Prefer the distro_name
	# directory when one was supplied, then a shim paired with an architecture-
	# matching boot hint CSV whose first field names that shim.
	shim_paths=$(find "$esp/EFI" -mindepth 2 -maxdepth 2 -type f -iname "shim${shim_arch}.efi" 2>/dev/null | sort)
	if [ -z "$shim_paths" ]; then
		echo "No shim${shim_arch}.efi found under $esp/EFI/*, skipping EFI boot entry creation" | tee $log_output
		return 0
	fi
	shim_path=$(printf '%s\n' "$shim_paths" | head -n1)
	distro_shim_path=
	paired_shim_path=
	paired_csv_label=
	csv_label=
	while IFS= read -r candidate_shim; do
		candidate_dir=$(dirname "$candidate_shim")
		candidate_distro_name=$(basename "$candidate_dir")
		candidate_is_distro=
		if [ ! -z "$distro_name" ] && [ "${candidate_distro_name,,}" == "${distro_name,,}" ]; then
			candidate_is_distro=true
			if [ -z "$distro_shim_path" ]; then
				distro_shim_path="$candidate_shim"
			fi
		fi

		# Match shim's lookup order: use BOOT.CSV only when the
		# architecture-specific file is absent, cannot be decoded, or has no
		# matching loader record with a non-empty label.
		candidate_shim_name=$(basename "$candidate_shim")
		candidate_csv_matches=
		candidate_csv_label=
		for candidate_csv_name in "$boot_csv_name" "BOOT.CSV"; do
			candidate_csv=$(find "$candidate_dir" -maxdepth 1 -type f -iname "$candidate_csv_name" -print -quit 2>/dev/null)
			[ -z "$candidate_csv" ] && continue
			candidate_csv_contents=$(iconv -f UTF-16 -t UTF-8 "$candidate_csv" 2>/dev/null)
			[ $? -ne 0 ] && continue

			# A boot hint can contain more than one loader record.
			while IFS= read -r candidate_csv_line || [ ! -z "$candidate_csv_line" ]; do
				candidate_csv_line=${candidate_csv_line%$'\r'}
				[ -z "$candidate_csv_line" ] && continue
				IFS=',' read -r candidate_loader candidate_label _ <<< "$candidate_csv_line"
				if [ ! -z "$candidate_label" ] && [ "${candidate_loader,,}" == "${candidate_shim_name,,}" ]; then
					candidate_csv_matches=true
					candidate_csv_label="$candidate_label"
					break
				fi
			done <<< "$candidate_csv_contents"
			[ "$candidate_csv_matches" == true ] && break
		done
		[ "$candidate_csv_matches" != true ] && continue

		if [ "$candidate_is_distro" == true ]; then
			shim_path="$candidate_shim"
			csv_label="$candidate_csv_label"
			break
		fi
		if [ -z "$paired_shim_path" ]; then
			paired_shim_path="$candidate_shim"
			paired_csv_label="$candidate_csv_label"
		fi
	done <<< "$shim_paths"
	if [ -z "$csv_label" ]; then
		if [ ! -z "$distro_shim_path" ]; then
			shim_path="$distro_shim_path"
		elif [ ! -z "$paired_shim_path" ]; then
			shim_path="$paired_shim_path"
			csv_label="$paired_csv_label"
		fi
	fi
	if [ "$(printf '%s\n' "$shim_paths" | wc -l)" -gt 1 ]; then
		echo "Multiple shim${shim_arch}.efi found on ESP, using $shim_path:" | tee $log_output
		printf '%s\n' "$shim_paths" | tee $log_output
	fi

	efi_dir=$(dirname "$shim_path")
	distro_dir=$(basename "$efi_dir")
	loader_rel="/EFI/$distro_dir/$(basename "$shim_path")"
	loader_path=$(echo "$loader_rel" | sed 's#/#\\#g')

	# Prefer the label recorded in the shim's own .csv hint file (the
	# authoritative source per the UEFI shim convention: <loader>,<label>,
	# <optional args>,<description>, UTF-16 encoded), falling back to the
	# ESP directory name.
	label="$csv_label"
	if [ -z "$label" ]; then
		label="$distro_dir"
	fi

	esp_part_num=$(get_part_num "$efi_dev")
	if [ -z "$esp_part_num" ]; then
		echo "Could not determine ESP partition number for $efi_dev, skipping EFI boot entry creation" | tee $log_output
		return 0
	fi

	# Delete every entry carrying our label, then create exactly one. This is
	# deliberately unconditional rather than "create only if missing":
	# reprovisioning the same image accumulates same-labelled entries that
	# cannot be told apart from the live one by label, and whichever of them
	# sorts first is what the machine boots. Replacing the whole set makes the
	# outcome independent of whatever was there before.
	#
	# It also cleans up entries the firmware has already given up on. When
	# the target of a boot option no longer resolves, AMI firmware prepends a
	# broken-entry sentinel and an END_ENTIRE node, and efibootmgr stops
	# rendering there, so the listing shows only:
	#   Boot000B* Ubuntu	VenHw(99e275e7-75a0-4b37-a2e6-c5385e6c00cb)
	# while the variable still holds the original
	# HD(15,GPT,815eb350-...)/File(\EFI\ubuntu\shimaa64.efi). One test node
	# had four such orphans, all labelled "Ubuntu", all pointing at an ESP
	# that no longer existed -- one per reprovision. Deleting by label catches
	# them without having to parse raw variables, because the label is the one
	# field the sentinel leaves intact.
	#
	# Trade-off: this is ESP-blind. A legitimately separate install of the
	# same distro on another disk in the same machine shares the label and
	# would be deleted too. That is acceptable for whole-node provisioning,
	# where the imager owns the box, but it is the reason this is scoped to
	# an exact label rather than a substring.
	#
	# "-B -L" needs efibootmgr >= 18 (delete_label() does not exist in 17)
	# and exits non-zero when nothing matched, which is the normal case on a
	# first install, so the failure is logged rather than treated as fatal.
	echo "Removing any existing EFI boot entries labelled $label" | tee $log_output
	delete_out=$(efibootmgr -B -L "$label" 2>&1)
	if [ $? -ne 0 ]; then
		echo "No existing EFI boot entry labelled $label to remove ($delete_out)" | tee $log_output
	fi

	echo "Creating EFI boot entry for $label ($loader_path on $image_disk part $esp_part_num)" | tee $log_output
	efibootmgr --create --disk "$image_disk" --part "$esp_part_num" --label "$label" --loader "$loader_path" 2>&1 | tee "$log_output"
	efi_create_status=${PIPESTATUS[0]}
	if [ "$efi_create_status" -ne 0 ]; then
		return "$efi_create_status"
	fi

	# Resolve the number efibootmgr assigned, so set_boot_order() can rank
	# this specific entry. It is not echoed in a parseable form, so find it by
	# walking BootOrder and taking the first entry carrying our label:
	# --create places the new entry at the front of BootOrder, which makes the
	# first match the one just created.
	#
	# Deliberately not "the only entry with this label". That would be true
	# whenever the delete above succeeded, but it silently stops being true if
	# delete-by-label is unavailable (efibootmgr <= 17) or fails for any other
	# reason, and picking a leftover then reintroduces exactly the bug this is
	# meant to fix. Ordering holds either way.
	efi_list=$(efibootmgr -v 2>&1)
	efi_list_status=$?
	if [ "$efi_list_status" -ne 0 ]; then
		echo "Failed to read EFI boot entries after creating $label: $efi_list" | tee "$log_output"
		return "$efi_list_status"
	fi
	installed_os_bootnum=
	label_matches=0
	IFS=',' read -r -a created_order <<< "$(echo "$efi_list" | grep '^BootOrder:' | sed -E 's/^BootOrder:[[:space:]]*//')"
	for bootnum in "${created_order[@]}"; do
		bootline=$(echo "$efi_list" | grep -E "^Boot$bootnum")
		[ -z "$bootline" ] && continue
		if [ "$(efi_entry_label "$bootline")" == "$label" ]; then
			label_matches=$((label_matches + 1))
			if [ -z "$installed_os_bootnum" ]; then
				installed_os_bootnum="$bootnum"
			fi
		fi
	done

	if [ -z "$installed_os_bootnum" ]; then
		echo "Warning: created EFI boot entry for $label but could not resolve its Boot####" | tee $log_output
	elif [ "$label_matches" -gt 1 ]; then
		# Only reachable if the delete did not take effect. Not fatal, since
		# the entry resolved above is still the one just created, but it means
		# leftovers are accumulating and should be looked at.
		echo "Warning: $label_matches EFI boot entries labelled $label remain after cleanup; using Boot$installed_os_bootnum" | tee $log_output
	fi
}

function set_boot_order() {
	local boot_order_status
	local efi_list_status

	if ! command -v efibootmgr >/dev/null 2>&1; then
		return 0
	fi

	efi_list=$(efibootmgr -v 2>&1)
	efi_list_status=$?
	if [ "$efi_list_status" -ne 0 ]; then
		echo "Could not read current EFI boot entries" | tee "$log_output"
		return "$efi_list_status"
	fi
	current_order_line=$(echo "$efi_list" | grep '^BootOrder:')
	if [ -z "$current_order_line" ]; then
		echo "Could not read current BootOrder, skipping reorder" | tee $log_output
		return 0
	fi
	current_order_csv=$(echo "$current_order_line" | sed -E 's/^BootOrder:[[:space:]]*//')
	IFS=',' read -r -a current_order <<< "$current_order_csv"

	# Rank the single Boot#### create_efi_boot_entry() resolved for this
	# install, not "every entry whose text looks like the distro". Grouping
	# by label preserves the relative order of same-labelled entries, so the
	# winner among them was decided by the pre-existing BootOrder -- the very
	# thing this function exists to normalize. Where a stale same-labelled
	# entry happened to sort first, the machine booted it.
	#
	# If the identifier is unknown (efibootmgr missing, no shim on the ESP,
	# creation failed) the OS entry falls through to "rest" and still lands
	# behind the network entries, which is the safe direction.
	network=()
	target=()
	rest=()
	for bootnum in "${current_order[@]}"; do
		entry_label=$(echo "$efi_list" | grep -E "^Boot$bootnum" | sed -E 's/^Boot[0-9A-Fa-f]{4}\*?[[:space:]]*//')
		lower_label=$(echo "$entry_label" | tr '[:upper:]' '[:lower:]')
		if [ ! -z "$installed_os_bootnum" ] && [ "$bootnum" == "$installed_os_bootnum" ]; then
			target=("$bootnum")
		elif is_network_entry "$lower_label"; then
			network+=("$bootnum")
		else
			rest+=("$bootnum")
		fi
	done

	new_order=("${network[@]}" "${target[@]}" "${rest[@]}")
	new_order_csv=$(IFS=,; echo "${new_order[*]}")

	if [ -z "$new_order_csv" ]; then
		echo "Computed empty boot order, skipping reorder" | tee $log_output
		return 0
	fi

	if [ "$new_order_csv" == "$current_order_csv" ]; then
		echo "Boot order already network-first then Boot${installed_os_bootnum:-<unresolved>}, no change needed" | tee $log_output
		return 0
	fi

	echo "Setting boot order to: $new_order_csv" | tee $log_output
	efibootmgr -o "$new_order_csv" 2>&1 | tee "$log_output"
	boot_order_status=${PIPESTATUS[0]}
	return "$boot_order_status"
}

function mount_efi() {
	local mount_status guest_esp guest_menu previous_mount= current_mount
	if [[ -n "${guest_fstab:-}" ]]; then
		# The boot partition is visible now, so /boot/efi can link elsewhere in the guest.
		guest_esp=$(guest_realpath /boot/efi) || return 1
		guest_menu=$(guest_realpath /boot/grub) || return 1
		# Mounting EFI over the menu would send update-grub's write to
		# the ESP and leave the file on the selected boot disk stale.
		if [[ "$guest_menu/" == "${guest_esp%/}/"* ]]; then
			echo "Guest /boot/efi resolves to $guest_esp and would cover the GRUB menu at $guest_menu. Use a separate ESP mountpoint." | tee "$log_output" >&2
			return 1
		fi
		efi_mountpoint="/mnt$guest_esp"
		# Even a failed mount can leave a new attachment. Remember which
		# mount is visible so cleanup can leave any older one in place.
		if [[ -e "$efi_mountpoint" ]]; then
			previous_mount=$(findmnt --kernel --target "$efi_mountpoint" --noheadings --output ID) || return 1
		fi
	fi

	if [ ! -z "$efifs_uuid" ]; then
		efi_dev=$(resolve_device_on_disk UUID "$efifs_uuid" "$image_disk") || return 1
	fi
	if [ ! -z "$efi_dev" ]; then
		mkdir -p "$efi_mountpoint" || return 1
		mount "$efi_dev" "$efi_mountpoint" 2>&1 | tee $log_output
		mount_status=${PIPESTATUS[0]}
	else
		chroot /mnt /bin/sh -c 'mount /boot/efi' 2>&1 | tee $log_output
		mount_status=${PIPESTATUS[0]}
	fi
	if [[ "$mount_status" -ne 0 && -n "${guest_fstab:-}" ]] && mountpoint -q -- "$efi_mountpoint"; then
		current_mount=$(findmnt --kernel --target "$efi_mountpoint" --noheadings --output ID) || return "$mount_status"
		if [[ "$current_mount" != "$previous_mount" ]]; then
			unmount_grub_esp "$efi_mountpoint" || return $?
		fi
	fi
	return "$mount_status"
}

function add_testing_user() {
	if [ -z "$forge_test_user" ]; then
		return 0
	fi
	if [ ! -f "/mnt/etc/passwd" ]; then
		return 0
	fi
	echo "useradd -s /bin/bash -d /home/$forge_test_user -m -G sudo $forge_test_user" > /mnt/test_user.sh 2>&1 | tee $log_output
	echo "echo \"$forge_test_user:$forge_test_pass\" | chpasswd" >> /mnt/test_user.sh 2>&1 | tee $log_output
	echo "passwd --expire $forge_test_user" >> /mnt/test_user.sh 2>&1 | tee $log_output
	chmod +x /mnt/test_user.sh 2>&1 | tee $log_output
	chroot /mnt /bin/sh -c ./test_user.sh 2>&1 | tee $log_output
	rm -f /mnt/test_user.sh 2>&1 | tee $log_output
}

# Read one assignment without sourcing the image. Keep the words escaped for
# a double-quoted shell assignment, splitting only outside kernel quotes.
function parse_grub_assignment() {
	local value=$1
	local -n words=$2
	local -n body=$3
	local -n substitution_count=$4
	local suffix='^([[:blank:]]+#.*)?[[:blank:]]*$'
	local single="^'([^']*)'${suffix#^}"
	local plain="^([[:alnum:]_.,:/@%+=-]*)${suffix#^}"
	local append='^"(\$GRUB_CMDLINE_LINUX|\$\{GRUB_CMDLINE_LINUX\})([[:blank:]]|")'
	local word="" quoted=0 i end char

	if [[ $value =~ $single ]]; then
		# A single-quoted dollar, backtick, quote or backslash stays literal.
		value=$(printf '%s' "${BASH_REMATCH[1]}" | sed 's/[\\"$`]/\\&/g') || return 1
		value="\"$value\""
	elif [[ $value =~ $plain ]]; then
		value="\"${BASH_REMATCH[1]}\""
	fi
	[[ $value == \"* ]] || return 1
	if [[ $value =~ $append ]]; then
		value=${value:1+${#BASH_REMATCH[1]}}
	else
		words=()
		body=""
		value=${value:1}
	fi

	for ((i=0; i<${#value}; i++)); do
		char=${value:i:1}
		case "$char" in
			'"')
				[[ $quoted == 0 && ${value:i+1} =~ $suffix ]] || return 1
				# Preserve whitespace and shell escapes for settings that copy this value.
				body+=${value:0:i}
				[[ -z $word ]] || words+=("$word")
				return 0
				;;
			'\')
				[[ ${value:i+1:1} != '"' ]] || quoted=$((1 - quoted))
				word+=${value:i:2}
				((i++))
				;;
			'$')
				# Keep command substitutions opaque, including any nested quotes.
				[[ ${value:i+1:1} == '(' ]] || return 1
				((substitution_count+=1))
				for ((end=i+2; end<${#value}; end++)); do
					[[ ${value:end:1} == ')' ]] || continue
					if sh -n <<< "x=${value:i:end-i+1}" 2>/dev/null; then
						break
					fi
				done
				word+=${value:i:end-i+1}
				i=$end
				;;
			'`') return 1 ;;
			[[:blank:]])
				if ((quoted)); then
					word+=$char
				elif [[ -n $word ]]; then
					words+=("$word")
					word=
				fi
				;;
			*) word+=$char ;;
		esac
	done
	return 1
}

# Only references between two assignments lose their source. Substitute the
# earlier literal there, leaving readers after the last assignment live.
function preserve_grub_references() {
	local -n config=$1
	local first=$2 last=$3 earlier=$4 i line prefix value suffix
	local reference='\$\{?GRUB_CMDLINE_LINUX([^[:alnum:]_]|$)'
	local lhs='[[:blank:]]*(export[[:blank:]]+)?[[:alpha:]_][[:alnum:]_]*='
	local double='"([^"\\]|\\.)*"'
	local assignment="^($lhs)($double|'[^']*'|[^[:blank:]\"']*)([[:blank:]]+#.*)?[[:blank:]]*$"
	local token='(\$GRUB_CMDLINE_LINUX|\$\{GRUB_CMDLINE_LINUX\})'
	local literal='([^"\\$`]|\\.)*'
	local quoted="^(\"$literal)$token($literal\")$"

	for ((i=first+1; i<last; i++)); do
		line=${config[i]-}
		[[ $line =~ $reference && ! $line =~ ^[[:blank:]]*# ]] || continue
		if [[ $line =~ $assignment ]]; then
			prefix=${BASH_REMATCH[1]}
			value=${BASH_REMATCH[3]}
			suffix=${line#"$prefix$value"}
			# Ignore references in comments, single quotes and escaped literals.
			[[ $value =~ $reference && $value != \'* ]] || continue
			[[ $value =~ ^\"$literal\"$ || $value =~ ^$literal$ ]] && continue
			# Quote bare copies so a value with spaces stays one assignment.
			[[ $value =~ ^$token$ ]] && value="\"$value\""
			# Never run, move or duplicate a guest command to recover its output.
			if [[ $earlier =~ ^$literal$ && $value =~ $quoted ]]; then
				config[i]="$prefix${BASH_REMATCH[1]}$earlier${BASH_REMATCH[4]}$suffix"
				continue
			fi
		fi
		echo "Unsupported GRUB_CMDLINE_LINUX reference in /etc/default/grub at line $i" >&2
		return 1
	done
}

function modify_grub_template() (
	local grub_file candidate line next name value arg i number=0
	local cmdline="" _ignored_body=""
	local previous cmdline_substitutions=0 _ignored_substitutions=0
	local -A position=()
	local -a lines=() _ignored
	local setting='(GRUB_CMDLINE_LINUX|GRUB_TERMINAL|GRUB_SERIAL_COMMAND)'
	local assignment="^[[:blank:]]*(export[[:blank:]]+)?$setting=(.*)$"
	local continuation='(^|[^\\])(\\\\)*\\$'
	local -a args=() result=() consoles=(console=tty0 "console=$serial_port,115200")

	grub_file=$(guest_realpath /etc/default/grub) || return 1
	grub_file="/mnt$grub_file"
	[[ -f "$grub_file" ]] || return 0
	sh -n "$grub_file" || return 1

	# Keep the last assignment at its original position so later settings
	# can still refer to it. Never guess the result of conditional assignments.
	while IFS= read -r line || [[ -n $line ]]; do
		((number+=1))
		if [[ $line =~ $assignment ]]; then
			name=${BASH_REMATCH[2]}
			value=${BASH_REMATCH[3]}
			if ! printf '%s\n' "${lines[@]}" | sh -n 2>/dev/null; then
				echo "Unsupported conditional $name in /etc/default/grub at line $number" >&2
				return 1
			fi
			previous=${position[$name]-}
			if [[ $name == GRUB_CMDLINE_LINUX && -n $previous ]]; then
				preserve_grub_references lines "$previous" "$number" "$cmdline" || return 1
			fi
			position[$name]=$number
			while [[ $value == \"* && $value =~ $continuation ]] && ! sh -n <<< "x=$value" 2>/dev/null; do
				IFS= read -r next || [[ -n $next ]] || return 1
				value=${value%?}$next
				((number+=1))
			done
			if [[ $name == GRUB_CMDLINE_LINUX ]]; then
				if parse_grub_assignment "$value" args cmdline cmdline_substitutions; then
					# Combining assignments can move a command or remove a value it reads.
					if [[ -n $previous ]] && ((cmdline_substitutions)); then
						echo "Cannot combine $name assignments with command substitution in /etc/default/grub" \
							"at lines $previous and ${position[$name]}" >&2
						return 1
					fi
					continue
				fi
			else
				# Only replace standalone assignments, never trailing commands.
				parse_grub_assignment "$value" _ignored _ignored_body _ignored_substitutions && continue
			fi
			echo "Unsupported $name assignment in /etc/default/grub at line $number" >&2
			return 1
		elif [[ ! $line =~ ^[[:blank:]]*# && $line =~ (^|[[:blank:]\;\&\|])$setting= ]]; then
			echo "Unsupported GRUB assignment in /etc/default/grub at line $number" >&2
			return 1
		else
			lines[number]=$line
		fi
	done < "$grub_file" || return 1

	# Replace the first two consoles in place, drop extras and insert any
	# missing consoles before the delimiter for init arguments.
	for ((i=0; i<${#args[@]}; i++)); do
		arg=${args[i]}
		case "$arg" in
			--) break ;;
			console=*|'\"console='*)
				((${#consoles[@]})) || continue
				arg=${consoles[0]}
				consoles=("${consoles[@]:1}")
				;;
		esac
		result+=("$arg")
	done
	result+=("${consoles[@]}" "${args[@]:i}")

	# Leave just one ordinary assignment per setting for grub-pc and tenant tools.
	lines[${position[GRUB_CMDLINE_LINUX]:-number+1}]="GRUB_CMDLINE_LINUX=\"${result[*]}\""
	lines[${position[GRUB_TERMINAL]:-number+2}]=GRUB_TERMINAL=serial
	lines[${position[GRUB_SERIAL_COMMAND]:-number+3}]="GRUB_SERIAL_COMMAND=\"serial --speed=115200 --unit=$serial_port_num --word=8 --parity=no --stop=1\""

	candidate=$(mktemp "$grub_file.XXXXXX") || return 1
	trap 'rm -f -- "$candidate"' EXIT
	printf '%s\n' "${lines[@]}" > "$candidate" || return 1
	sh -n "$candidate" || return 1
	cp --attributes-only --preserve=mode,ownership,xattr "$grub_file" "$candidate" || return 1
	mv -f -- "$candidate" "$grub_file"
)

function parse_kernel_cmdline_argument() {
	local argument=$1

	case "$argument" in
		insecure_tls=*)
			insecure_tls=${argument#insecure_tls=}
			;;
		image_url=*)
			image_url=${argument#image_url=}
			;;
		image_sha=*)
			image_sha=${argument#image_sha=}
			;;
		image_auth_type=*)
			image_auth_type=${argument#image_auth_type=}
			;;
		image_auth_token=*)
			image_auth_token=${argument#image_auth_token=}
			;;
		image_disk=*)
			image_disk=${argument#image_disk=}
			;;
		image_distro_name=*)
			distro_name=${argument#image_distro_name=}
			distro_name=${distro_name,,}
			;;
		image_distro_version=*)
			distro_version=${argument#image_distro_version=}
			;;
		image_distro_release=*)
			distro_release=${argument#image_distro_release=}
			;;
		"ds=nocloud;"*|"ds=nocloud-net;"*)
			local nocloud_options="${argument#*;};" nocloud_option seed_url=
			while [ -n "$nocloud_options" ]; do
				nocloud_option=${nocloud_options%%;*}
				nocloud_options=${nocloud_options#*;}
				case "$nocloud_option" in
					s=*|seedfrom=*)
						seed_url=${nocloud_option#*=}
						;;
				esac
			done
			if [ -z "$seed_url" ]; then
				return 1
			fi
			cloud_init_url=$seed_url
			;;
		create_forge_test_user=*)
			user_pass=${argument#create_forge_test_user=}
			forge_test_user=${user_pass%%:*}
			forge_test_pass=${user_pass#*:}
			;;
		rootfs_uuid=*)
			rootfs_uuid=${argument#rootfs_uuid=}
			;;
		rootfs_label=*)
			rootfs_label=${argument#rootfs_label=}
			;;
		bootfs_uuid=*)
			bootfs_uuid=${argument#bootfs_uuid=}
			;;
		efifs_uuid=*)
			efifs_uuid=${argument#efifs_uuid=}
			;;
		update_grub_template=*)
			update_grub_template=${argument#update_grub_template=}
			;;
		update_grub_cfg=*)
			update_grub_cfg=${argument#update_grub_cfg=}
			;;
		*)
			return 1
			;;
	esac

	return 0
}

function local_image_path() {
	# OCI registries serve blobs at .../blobs/sha256:<hash>, so the downloaded
	# image can be named sha256:<hash>. qemu-img parses the text before a colon
	# as a protocol and fails with "Unknown protocol 'sha256'", so anchor a
	# bare filename to the working directory.
	case "$file" in
		/* | ./*) printf '%s\n' "$file" ;;
		*) printf './%s\n' "$file" ;;
	esac
}

# Check disk capacity, QCOW2 consistency and raw image signatures before cleanup.
function validate_image() {
	local image_path info format size capacity status
	image_path=$(local_image_path)
	capacity=$(blockdev --getsize64 "$image_disk") || return 1
	info=$(qemu-img info --output=json "$image_path") || return 1
	format=$(jq -er '.format | strings | select(length > 0)' <<< "$info") || return 1
	size=$(jq -er '.["virtual-size"] | numbers' <<< "$info") || return 1
	if [[ ! $size =~ ^[1-9][0-9]*$ || ! $capacity =~ ^[1-9][0-9]*$ || $size -gt $capacity ]]; then
		echo "Invalid image size $size for disk capacity $capacity bytes" | tee "$log_output" >&2
		return 1
	fi
	case "$format" in
		qcow2)
			# Even with -q, QEMU can report every bad cluster. Drain the entire
			# stream so limiting serial output cannot interrupt the check.
			qemu-img check -q -f qcow2 "$image_path" 2>&1 |
				awk 'NR <= 3 { print } END { if (NR > 3) print NR - 3 " more diagnostics suppressed" }' |
				tee "$log_output" >&2
			status=${PIPESTATUS[0]}
			case "$status" in
				0) return 0 ;;
				3)
					echo "WARNING: QCOW2 image has leaked clusters only, continuing" | tee "$log_output" >&2
					return 0
					;;
				*)
					echo "QCOW2 consistency check failed (qemu-img exited $status)" | tee "$log_output" >&2
					return "$status"
					;;
			esac
			;;
		# QEMU also identifies arbitrary downloads as raw.
		raw) blkid -p "$image_path" >/dev/null ;;
		*)
			echo "Unsupported image format '$format'. Supported formats are qcow2 and raw." | tee "$log_output" >&2
			return 1
			;;
	esac
}

# Compare every target PV with the complete VG before changing activation.
# A PV with no local metadata can look unassigned if we scan only this disk.
function target_lvm_inventory() {
	local layout inventory

	layout=$(lsblk -Jblo MAJ:MIN,TYPE,FSTYPE,SIZE,MODEL,SERIAL "$image_disk") || return 1
	inventory=$(pvs --allpvs --foreign --shared --reportformat json_std --units b --nosuffix \
		-o pv_major,pv_minor,pv_name,pv_uuid,pv_size,vg_name,vg_uuid,vg_size,pv_count,vg_missing_pv_count,pv_in_use) || return 1

	# Match by device number so different aliases for a PV cannot change ownership.
	jq -ce --argjson layout "$layout" --arg disk "$image_disk" '
		INDEX(.report[0].pv[]; "\(.pv_major):\(.pv_minor)") as $pvs
		| $layout.blockdevices
		| first(.[] | select(.type == "disk")) as $target
		| map(
			.["maj:min"] as $dev
			| if .type == "lvm" then empty
			  elif .type != "disk" and .type != "part" then error("Unsupported device \($dev) (\(.type))")
			  elif .fstype == "LVM2_member" and $pvs[$dev] == null then error("Missing LVM inventory for \($dev)")
			  else ($pvs[$dev] // empty) + {dev: $dev} end
			| if .vg_missing_pv_count != 0 or
			     (.vg_uuid | type) != "string" or (.vg_uuid == "" and .pv_in_use != 0)
			  then error("Incomplete or ambiguous LVM membership on \($dev)")
			  else . end
		)
		| {
			disk: $target,
			pvs: map({dev, pv_uuid, pv_name, pv_size}),
			groups: (map(select(.vg_uuid != "")) | group_by(.vg_uuid) | map(
				if length == .[0].pv_count then
					{uuid: .[0].vg_uuid, name: .[0].vg_name, size: .[0].vg_size, devices: (map(.pv_name) | join(","))}
				else error("Volume group \(.[0].vg_name) (UUID \(.[0].vg_uuid)) is not entirely on \($disk)") end
			))
		}
	' <<< "$inventory"
}

# Query LV state only for the target groups, before deactivation or after
# activation. This report is informational and never determines what we change.
function log_target_storage() {
	local phase=$1 inventory=$2 devices volumes='[]'
	devices=$(jq -r '[.groups[].devices] | join(",")' <<< "$inventory") || return 1
	if [[ -n $devices ]]; then
		volumes=$(lvs --devices "$devices" --reportformat json_std --units b --nosuffix \
			-o vg_uuid,lv_name,lv_size,lv_active_locally | jq -ce '.report[0].lv | arrays') || {
			echo "WARNING: Could not list logical volumes on $image_disk" >&2
			volumes='[]'
		}
	fi
	jq -r --arg phase "$phase" --arg disk "$image_disk" --argjson volumes "$volumes" '
		def size:
			tonumber | if . >= 1073741824 then "\(. / 1073741824 * 100 | round / 100) GiB"
			else "\(. / 1048576 * 100 | round / 100) MiB" end;
		def state: if . == 1 then "active" elif . == 0 then "inactive" else "unknown" end;
		if $phase == "Existing" then
			"Target disk \($disk) (\(.disk.size | size))",
			"  Model   \(.disk.model // "unknown")",
			"  Serial  \(.disk.serial // "unknown")"
		else empty end,
		if .pvs == [] then "No \($phase | ascii_downcase) LVM storage detected on \($disk)"
		else
			"\($phase) LVM storage detected on \($disk)",
			(.pvs[] | "  PV  \(.pv_name)  \(.pv_size | size)"),
			(.groups[] as $vg |
				"  VG  \($vg.name)  \($vg.size | size)",
				($volumes[] | select(.vg_uuid == $vg.uuid) |
					"  LV  \($vg.name)/\(.lv_name)  \(.lv_size | size)  \(.lv_active_locally | state)"))
		end
	' <<< "$inventory"
}

# For a removed partition, pvscan --cache also deletes the lookup file
# by VG name. Another disk can have a different VG with the same name.
# Remove only the online record matching both the target PV and device.
function forget_target_pv() {
	local dev=$1 pvid=${2//-/} record recorded_dev
	[[ $pvid =~ ^[[:alnum:]!#]{32}$ ]] || return 1
	record="/run/lvm/pvs_online/$pvid"
	[[ -f $record ]] || return 0
	IFS= builtin read -r recorded_dev <"$record" || return 1
	if [[ $recorded_dev == "$dev" ]]; then
		rm -f -- "$record" || return 1
	fi
}

function release_existing_disk_state() (
	set -o pipefail
	local inventory layout uuid name dev pvid
	inventory=$(target_lvm_inventory) || return 1
	log_target_storage Existing "$inventory" || echo "WARNING: Could not display existing storage on $image_disk" >&2
	echo "WARNING: Existing data on $image_disk will be lost"
	jq -r '.groups[] | [.uuid, .name] | @tsv' <<< "$inventory" |
		while IFS=$'\t' builtin read -r uuid name; do
			echo "Deactivating volume group $name"
			vgchange -an --select "vg_uuid=$uuid" || return 1
		done || return 1
	udevadm settle || return 1

	# Refuse mounts, swap and any remaining holders, including reactivated LVs.
	layout=$(lsblk -Jlo TYPE,MOUNTPOINTS "$image_disk") || return 1
	if ! jq -e '
		.blockdevices
		| any(.type == "disk") and
		  all((.type == "disk" or .type == "part") and all(.mountpoints[]; . == null))
	' <<< "$layout" >/dev/null; then
		echo "Cannot confirm that $image_disk is free of mounts and holders" >&2
		return 1
	fi
	echo "Removing existing disk signatures from $image_disk"
	wipefs --all "$image_disk" || return 1
	partprobe "$image_disk" || true
	udevadm settle || return 1

	# Confirm the old partitions are gone before marking their PVs offline.
	# Slurp the report so even empty output fails the check with jq 1.6.
	if ! lsblk -Jlo TYPE "$image_disk" | jq -se 'map(.blockdevices[].type) == ["disk"]' >/dev/null; then
		echo "Cannot confirm that all partitions and holders have been removed from $image_disk" >&2
		return 1
	fi

	# A recreated partition can have the same PV UUID but a different device
	# number. Tell LVM the old PV is offline before the image reappears.
	if jq -e '.pvs | length > 0' <<< "$inventory" >/dev/null; then
		echo "Clearing stale LVM device records for $image_disk"
	fi
	jq -r '.pvs[] | [.dev, .pv_uuid] | @tsv' <<< "$inventory" |
		while IFS=$'\t' builtin read -r dev pvid; do
			if ! forget_target_pv "$dev" "$pvid"; then
				echo "Failed to clear LVM device record for $dev" >&2
				return 1
			fi
		done || return 1
	echo "Disk cleanup completed successfully on $image_disk"
)

function activate_image_volume_groups() (
	set -o pipefail
	local inventory uuid name devices
	udevadm settle || return 1
	inventory=$(target_lvm_inventory) || return 1
	# Read the new image's UUIDs and restrict each activation to its own PVs.
	jq -r '.groups[] | [.uuid, .name, .devices] | @tsv' <<< "$inventory" |
		while IFS=$'\t' builtin read -r uuid name devices; do
			echo "Activating volume group $name"
			vgchange -aay --activationmode complete --devices "$devices" --select "vg_uuid=$uuid" || return 1
		done || return 1
	udevadm settle || return 1
	log_target_storage New "$inventory" || echo "WARNING: Could not display new storage on $image_disk" >&2
)

# Writes the downloaded image to image_disk and returns qemu-img's status, not tee's.
function write_image_to_disk() {
	local image_path
	image_path=$(local_image_path)
	echo "Imaging $file to $image_disk" | tee $log_output
	qemu-img convert -p -O raw -S 0 "$image_path" "$image_disk" 2>&1 | tee $log_output
	local ret=${PIPESTATUS[0]}
	if [ $ret -ne 0 ]; then
		echo "Imaging failed $ret" | tee $log_output
	fi
	return $ret
}

# Keep udev from activating old LVM metadata under a partially written GPT.
# Release the whole-disk lock before partprobe, which waits for udev itself.
function write_image_and_update_gpt() (
	local disk_fd status
	if ! exec {disk_fd}<"$image_disk" || ! flock -x "$disk_fd"; then
		echo "Failed to lock $image_disk for imaging" | tee "$log_output" >&2
		return 1
	fi
	write_image_to_disk || return $?
	sgdisk -epv "$image_disk" 2>&1 | tee "$log_output"
	status=${PIPESTATUS[0]}
	# sgdisk returns 3 for a non-GPT image when conversion was not requested.
	if [[ "$status" -ne 0 && "$status" -ne 3 ]]; then
		echo "Failed to update GPT on $image_disk (sgdisk exited $status)" | tee "$log_output"
		return 1
	fi
)

function main() {

	get_serial_port
	# look for a distro and version (and release for centos)
	#  image_distro_name=ubuntu
	#  image_distro_version=20.04
	# or a url for a disk image (and a sha256 optionally)
	#  image_url=<url>
	#  image_sha accepts a bare SHA-1/256/384/512 hex digest or sha256:<64 hex digits>
	# use the disk the tenant specified optionally
	#  image_disk=/dev/nvme0n1
	#  image_disk=smallest
	local -a kernel_arguments
	local argument
	read -r -a kernel_arguments < /proc/cmdline
	for argument in "${kernel_arguments[@]}"
	do
		parse_kernel_cmdline_argument "$argument" || true
	done
	configure_curl_args
	if [ -z "$rootfs_uuid" ] && [ -z "$rootfs_label" ]; then
		rootfs_label="cloudimg-rootfs" #default rootfs name for cloud images
	fi

	if [ ! -z "$distro_name" ]; then
		get_distro_image || return 1
	fi

	if [ -z "$image_url" ]; then
		echo "Could not resolve disk image to use from arguments in /proc/cmdline" | tee $log_output
		return 1;
	fi

	if ! build_image_auth_args; then
		echo "Failed to prepare image authentication" | tee "$log_output"
		return 1
	fi
	if [ -n "$image_auth_header_file" ]; then
		# Safety net for an interrupted download: the normal-path cleanup
		# below removes the file and clears this trap once curl_url returns.
		trap 'rm -f "$image_auth_header_file"' EXIT INT TERM
	fi

	announce_image_download
	if ! curl_url "$image_url" "${image_auth[@]}"; then
		echo "Failed to download image" | tee "$log_output"
		return 1
	fi
	if [ -n "$image_auth_header_file" ]; then
		rm -f "$image_auth_header_file"
		trap - EXIT INT TERM
	fi
	if [ ! -z "$image_sha" ]; then
		echo "Verifying image with digest $image_sha" | tee $log_output
		if ! verify_sha "$image_sha"; then
			echo "Image checksum validation failed" | tee $log_output
			return 1;
		fi
	fi
	if [ -z "$image_disk" -o "$image_disk" == "smallest" ]; then
		find_bootdisk
	fi
	resolved_image_disk=$(readlink -e -- "$image_disk")
	if [ -z "$resolved_image_disk" ] || [ ! -b "$resolved_image_disk" ]; then
		echo "Image disk $image_disk does not exist or is not a block device" | tee "$log_output"
		return 1;
	fi
	image_disk_type=$(lsblk -dnro TYPE "$resolved_image_disk")
	if [ "$image_disk_type" != "disk" ]; then
		echo "Image disk $image_disk is not a whole-disk block device" | tee "$log_output"
		return 1;
	fi
	image_disk=$resolved_image_disk
	precheck_image_identifiers || return 1
	if ! validate_image; then
		echo "Image validation failed for $image_disk" | tee "$log_output" >&2
		return 1
	fi
	echo "Image validation passed" | tee "$log_output"
	release_existing_disk_state 2>&1 | tee "$log_output" >&2
	if [[ ${PIPESTATUS[0]} -ne 0 ]]; then
		echo "Failed to release existing storage on $image_disk" | tee "$log_output" >&2
		return 1
	fi

	write_image_and_update_gpt || return $?

	local status
	echo "Refreshing partition table on $image_disk" | tee "$log_output"
	partprobe "$image_disk" 2>&1 | tee "$log_output"
	status=${PIPESTATUS[0]}
	if [[ "$status" -ne 0 ]]; then
		echo "Failed to refresh partition table on $image_disk (partprobe exited $status)" | tee "$log_output"
		return 1
	fi
	activate_image_volume_groups 2>&1 | tee "$log_output" >&2
	if [[ ${PIPESTATUS[0]} -ne 0 ]]; then
		echo "Failed to activate image storage on $image_disk" | tee "$log_output" >&2
		return 1
	fi
	if [ ! -z "$rootfs_uuid" -o ! -z "$rootfs_label" ]; then
		# find the root partition/volume
		get_root_dev || return 1
		echo "Root device [$root_dev]" | tee $log_output
		if [ -b "$root_dev" ]; then
			mount "$root_dev" /mnt 2>&1 | tee "$log_output"
			status=${PIPESTATUS[0]}
			if [[ "$status" -ne 0 ]]; then
				echo "Failed to mount root filesystem $root_dev on /mnt (mount exited $status)" | tee "$log_output"
				return 1
			fi
			if [ "${update_grub_template}" == "yes" ]; then
				echo "Updating grub template" | tee "$log_output"
				modify_grub_template 2>&1 | tee "$log_output" >&2
				if [[ ${PIPESTATUS[0]} -ne 0 ]]; then
					umount /mnt 2>&1 | tee "$log_output"
					echo "Failed to update /etc/default/grub" | tee "$log_output" >&2
					return 1
				fi
			fi
			if [ "${update_grub_cfg}" == "yes" ]; then
				echo "Updating grub cfg" | tee $log_output
				if ! modify_grub_cfg; then
					umount /mnt 2>&1 | tee "$log_output"
					return 1
				fi
			fi
			if [ ! -z "$cloud_init_url" ]; then
				if ! add_cloud_init; then
					umount /mnt 2>&1 | tee "$log_output"
					return 1
				fi
			fi
			add_testing_user
			umount /mnt 2>&1 | tee "$log_output"
			status=${PIPESTATUS[0]}
			if [[ "$status" -ne 0 ]]; then
				echo "Failed to unmount root filesystem $root_dev from /mnt (umount exited $status)" | tee "$log_output"
				return 1
			fi
			expand_root_fs
		fi
	fi
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
	if ! main; then
		echo "Imaging failed; reboot suppressed" | tee "$log_output" >&2
		exit 1
	fi
	echo "Rebooting" | tee $log_output
	systemctl reboot | tee $log_output
fi
