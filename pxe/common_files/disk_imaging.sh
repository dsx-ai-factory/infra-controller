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
	sha=$1

	len=${#sha}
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
	image_sha=$(awk -v f="$file" '{n=$2; sub(/^\*/, "", n)} n==f {print; exit}' shafile)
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
		curl_download "$cloud_init_url/$cloud_init_file" -L \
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
	local disk=$1 part_num
	part_num=$(sgdisk -p "$disk" 2>/dev/null | awk '{for (i=1;i<=NF;i++) if ($i=="EF00") {print $1; exit}}')
	if [ -z "$part_num" ]; then
		return 1
	fi
	partition_on_disk "$disk" "$part_num"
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
	shift 3 # Optional device paths restrict the lookup.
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
	blkid_output=$(blkid -c /dev/null -t "$identifier_type=$identifier" -o device "$@" 2>"$blkid_stderr_file")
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

# Decode an fstab field after splitting the row, preserving literal backslashes.
function decode_fstab_field() {
	local -n field=$1
	local rest=$field decoded= escape byte octal='\\[0-7]{3}'
	while [[ "$rest" =~ $octal ]]; do
		escape=${BASH_REMATCH[0]}
		decoded+=${rest%%"$escape"*}
		rest=${rest#*"$escape"}
		printf -v byte '%b' "\\0${escape:1}"
		# libmount returns the field up to the first decoded NUL.
		if [[ -z "$byte" ]]; then
			field=$decoded
			return
		fi
		decoded+=$byte
	done
	field=$decoded$rest
}

function fstab_identifier() {
	local spec=$1 fstab=$2 mountpoint=$3
	# A udev label alias additionally encodes unsafe bytes as \xNN.
	case "$spec" in
		UUID=*|LABEL=*|PARTUUID=*|PARTLABEL=*) printf '%s=%s\n' "${spec%%=*}" "${spec#*=}" ;;
		/dev/disk/by-uuid/?*) printf 'UUID=%s\n' "${spec#/dev/disk/by-uuid/}" ;;
		/dev/disk/by-label/?*) printf 'LABEL="%b"\n' "${spec#/dev/disk/by-label/}" ;;
		/dev/disk/by-partuuid/?*) printf 'PARTUUID=%s\n' "${spec#/dev/disk/by-partuuid/}" ;;
		/dev/disk/by-partlabel/?*) printf 'PARTLABEL="%b"\n' "${spec#/dev/disk/by-partlabel/}" ;;
		*)
			echo "$fstab names $mountpoint by [$spec], which cannot be resolved on $image_disk; use a filesystem or partition UUID or label" | tee "$log_output" >&2
			return 1 ;;
	esac
}

# The Noble imager provides dpkg-realpath. Absolute links belong to the guest.
function guest_path() {
	local resolved
	# The /./ prefix distinguishes /mnt inside the guest from the host root.
	resolved=$(dpkg-realpath --root "$1" "/.$2") || return 1
	printf '%s%s\n' "$1" "$resolved"
}

function guest_fstab_entry() {
	local image_root=$1 fstab=$2 mountpoint=$3
	local -n entry_source=$4 entry_type=$5 entry_options=$6
	local source target fs_type mount_opts rest resolved canonical parent prefix
	entry_source= entry_type= entry_options=
	canonical=$(guest_path "$image_root" "$mountpoint") || return 1
	while read -r source target fs_type mount_opts rest || [[ -n "$source" ]]; do
		[[ -n "$target" && "$source" != '#'* ]] || continue
		decode_fstab_field target
		[[ "$target" == /* ]] || continue
		resolved=$(guest_path "$image_root" "$target" 2>/dev/null) || continue
		[[ "$resolved" == "$canonical" ]] || continue
		# dpkg-realpath folds .. even when the preceding directory is missing.
		# Check that directory before accepting the row.
		prefix=$target/
		while [[ "$prefix" == */../* ]]; do
			prefix=${prefix%/../*}
			parent=$(guest_path "$image_root" "${prefix:-/}") && [[ -d "$parent" ]] || continue 2
		done
		# A child mount is looked up after its parent is mounted. A stale
		# link on the underlay cannot turn it into another parent declaration.
		# Strip trailing separators and dots, but resolve .. after symlinks.
		while [[ "$target" == */ || "$target" == */. ]]; do target=${target%/*}; done
		if [[ "${target##*/}" != .. && -n "${target%/*}" ]]; then
			parent=$(guest_path "$image_root" "${target%/*}") || return 1
			[[ "$parent" != "$canonical" && "$parent" != "$canonical/"* ]] || continue
		fi
		[[ "$mount_opts" != '#'* ]] || mount_opts=
		decode_fstab_field source
		decode_fstab_field fs_type
		decode_fstab_field mount_opts
		if [[ -n "$entry_source" && ( "$source" != "$entry_source" || "$fs_type" != "$entry_type" || "$mount_opts" != "$entry_options" ) ]]; then
			return 1
		fi
		entry_source=$source entry_type=$fs_type entry_options=$mount_opts
	done < "$fstab" || return 1
}

function resolve_boot_partition() {
	local image_root=$1 fstab grub_directory
	local spec= fstab_type options= identifier selected_id declared_id subtree= root_override=
	local option_keys quoted_value='"[^"]*("|$)'
	local -a matches=()

	boot_part=
	boot_part_source=
	if [ -n "$bootfs_uuid" ]; then
		boot_part=$(resolve_device_on_disk UUID "$bootfs_uuid" "$image_disk") || return 1
		boot_part_source=override
		if [[ "$boot_part" == "$root_dev" || "$boot_part" -ef "$root_dev" ]]; then
			root_override=yes
		fi
	fi

	fstab=$(guest_path "$image_root" /etc/fstab) || return 1
	if [ -f "$fstab" ]; then
		guest_fstab_entry "$image_root" "$fstab" /boot spec fstab_type options || {
			echo "Cannot read a unique /boot declaration from $fstab" | tee "$log_output" >&2
			return 1
		}
	fi
	# Commas inside double-quoted mount-option values do not separate keys.
	option_keys=$options
	while [[ "$option_keys" =~ $quoted_value ]]; do
		option_keys=${option_keys/"${BASH_REMATCH[0]}"/_}
	done
	case ",$option_keys," in
		*,subvol=*|*,subvolid=*) subtree=subvolume ;;
		*,[Xx]-mount.subdir=*) subtree=subdirectory ;;
	esac
	if [[ -n "$spec" && -z "$boot_part" ]]; then
		if [ -n "$subtree" ]; then
			echo "Unsupported /boot $subtree selection in $fstab: $options" | tee "$log_output" >&2
			return 1
		fi
		identifier=$(fstab_identifier "$spec" "$fstab" /boot) || return 1
		boot_part=$(resolve_device_on_disk "${identifier%%=*}" "${identifier#*=}" "$image_disk") || return 1
		boot_part_source=fstab
	elif [[ -n "$spec" && ( -n "$subtree" || -n "$root_override" ) ]]; then
		# A matching declaration still describes a mount at /boot, even if
		# the selected device is also mounted at /. Ignore displaced entries.
		case "$spec" in
			/dev/disk/by-uuid/*|/dev/disk/by-label/*|/dev/disk/by-partuuid/*|/dev/disk/by-partlabel/*|UUID=*|LABEL=*|PARTUUID=*|PARTLABEL=*)
				identifier=$(fstab_identifier "$spec" "$fstab" /boot) || return 1
				find_devices_by_identifier "${identifier%%=*}" "${identifier#*=}" matches "$boot_part" || return 1 ;;
			*)
				if [[ "$boot_part" == "$spec" || "$boot_part" -ef "$spec" ]]; then
					matches+=("$boot_part")
				else
					selected_id=$(lsblk -dnro MAJ:MIN "$boot_part") &&
						declared_id=$(lsblk -dnro MAJ:MIN "$spec") &&
						[[ -n "$selected_id" && -n "$declared_id" ]] || {
						echo "Cannot compare /boot declaration $spec with $boot_part" | tee "$log_output" >&2
						return 1
					}
					[[ "$selected_id" != "$declared_id" ]] || matches+=("$boot_part")
				fi ;;
		esac
		if [[ -n "$subtree" && ${#matches[@]} -ne 0 ]]; then
			echo "Unsupported /boot $subtree selection in $fstab: $options" | tee "$log_output" >&2
			return 1
		fi
	fi

	if [ -n "$boot_part" ]; then
		case "$boot_part_source" in
			override) echo "Resolved /boot from bootfs_uuid=$bootfs_uuid to $boot_part" ;;
			fstab) echo "Resolved /boot from $fstab to $boot_part" ;;
		esac | tee "$log_output"
	elif [ -f "$fstab" ]; then
		echo "$fstab has no /boot entry; /boot stays on the root filesystem" | tee "$log_output"
		return 0
	else
		grub_directory=$(guest_path "$image_root" /boot/grub) || return 1
		if [ -d "$grub_directory" ]; then
			echo "No $fstab in the image; using the GRUB directory on root" | tee "$log_output"
			return 0
		fi
		boot_part=$(partition_on_disk "$image_disk" 1)
		boot_part_source=default
		echo "No $fstab in the image; defaulting /boot to $boot_part" | tee "$log_output"
	fi
	if [[ "$boot_part_source" != fstab && ${#matches[@]} == 0 && ( "$boot_part" == "$root_dev" || "$boot_part" -ef "$root_dev" ) ]]; then
		echo "$boot_part is the root filesystem; /boot stays on it" | tee "$log_output"
		boot_part=
		boot_part_source=
	fi
	return 0
}

# The destination must be on the boot mount or in the guest's EFI tree.
# A standard boot path can resolve outside /boot on a root-backed image.
function valid_grub_destination() {
	local image_root=$1 boot_path=$2 esp_path=$3 resolved=$4
	shift 4
	local dest="$image_root$resolved" standard path boot_id dest_id
	case "$resolved" in
		"$esp_path"/grub.cfg|"$esp_path"/*/grub.cfg) return 0 ;;
		*/grub.cfg) ;;
		*) return 1 ;;
	esac
	if [[ "$resolved" != "$boot_path/"* ]]; then
		[[ -f "$dest" ]] || return 1
		for standard in "$@"; do
			path=$(guest_path "$image_root" "$standard") || return 1
			[[ "$path" != "$dest" ]] || break
		done
		[[ "$path" == "$dest" ]] || return 1
	fi
	# findmnt needs an existing path when recovering a missing grub.cfg.
	[[ -e "$dest" ]] || dest=${dest%/*}
	boot_id=$(findmnt -nro ID --target "$image_root$boot_path") &&
		dest_id=$(findmnt -nro ID --target "$dest") && [[ -n "$boot_id" && "$boot_id" == "$dest_id" ]]
}

# Verify the stock AlmaLinux forwarder against GRUB's view of the target.
# Other GRUB scripts require operator repair when their target is missing.
function grub_forwarder_loads_target() {
	local image_root=$1 config=$2 target_dir=${3%/*} uuid path
	uuid=$(chroot "$image_root" grub2-probe --target=fs_uuid "$target_dir") &&
		path=$(chroot "$image_root" grub2-mkrelpath "$target_dir") || return 1
	[[ "$uuid" =~ ^[a-zA-Z0-9-]+$ && "$path" =~ ^/[a-zA-Z0-9._/-]*$ ]] || return 1
	awk -v uuid="$uuid" -v path="$path" '
		{ $1 = $1 }
		/^### BEGIN \/etc\/grub.d\// { exit 1 }
		/^#/ || !NF { next }
		step == 0 && $0 == "search --no-floppy --root-dev-only --fs-uuid --set=dev " uuid { step++; next }
		step == 1 && $0 == "set prefix=($dev)" path { step++; next }
		step == 2 && $0 == "export $prefix" { step++; next }
		(step == 2 || step == 3) && $0 == "configfile $prefix/grub.cfg" { step = 4; next }
		{ exit 1 }
		END { if (step != 4) exit 1 }
	' "$config"
}

function regenerate_grub_cfg() {
	local image_root=$1
	local generator=$2 esp_mount=$3 boot_path=$4 esp_path= grub_cfg= candidate resolved missing_target= missing_efi=
	local -a grub_args=() boot_configs=(/boot/grub/grub.cfg /boot/grub.cfg /boot/grub2/grub.cfg)

	if [ "${generator##*/}" = update-grub ]; then
		chroot "$image_root" "$generator" 2>&1 | tee "$log_output"
		return "${PIPESTATUS[0]}"
	fi

	esp_path=${esp_mount#"$image_root"}
	# The guest's EFI link chooses between ESP-resident and boot-resident
	# configurations. Older installations may supply only the general link.
	for candidate in /etc/grub2-efi.cfg /etc/grub2.cfg "${boot_configs[@]}"; do
		case "$candidate" in
			/etc/*) chroot "$image_root" test -L "$candidate" || continue ;;
			*) chroot "$image_root" test -f "$candidate" || continue ;;
		esac
		resolved=$(chroot "$image_root" readlink -f "$candidate") || {
			[[ "$candidate" == /etc/grub2.cfg ]] && continue
			echo "Cannot resolve guest GRUB configuration $candidate" | tee "$log_output" >&2
			return 1
		}
		valid_grub_destination "$image_root" "$boot_path" "$esp_path" "$resolved" "${boot_configs[@]}" || {
			echo "Unexpected $candidate target: $resolved" | tee "$log_output" >&2
			return 1
		}
		if [[ "$candidate" == /etc/* ]] && ! chroot "$image_root" test -f "$candidate"; then
			if [[ -n "$missing_target" && "$missing_target" != "$resolved" ]]; then
				echo "Ambiguous GRUB configurations: $missing_target and $resolved" | tee "$log_output" >&2
				return 1
			fi
			missing_target=$resolved
			[[ "$candidate" != /etc/grub2-efi.cfg ]] || missing_efi=yes
			continue
		fi
		if [[ -n "$grub_cfg" && "$grub_cfg" != "$resolved" ]]; then
			echo "Ambiguous GRUB configurations: $grub_cfg and $resolved" | tee "$log_output" >&2
			return 1
		fi
		grub_cfg=$resolved
		[[ "$candidate" == /etc/* ]] && break
	done
	if [[ -n "$missing_target" && -n "$grub_cfg" && "$grub_cfg" != "$missing_target" ]]; then
		echo "Ambiguous GRUB configurations: $missing_target and $grub_cfg" | tee "$log_output" >&2
		return 1
	fi
	# An older guest may keep its primary config on the ESP. A generated
	# config has grub.d section markers; a forwarding stub must be preserved.
	if [ -z "$grub_cfg" ]; then
		for candidate in "$esp_mount"/EFI/*/grub.cfg; do
			[ -f "$candidate" ] || continue
			if [[ -n "$missing_efi" ]]; then
				grub_forwarder_loads_target "$image_root" "$candidate" "$missing_target" || {
					echo "Ambiguous GRUB configurations: cannot verify that ${candidate#"$image_root"} loads $missing_target; repair the EFI configuration link and forwarding file in the image and retry" | tee "$log_output" >&2
					return 1
				}
				continue
			fi
			if [ -n "$grub_cfg" ]; then
				echo "Ambiguous grub.cfg files on the EFI filesystem" | tee "$log_output" >&2
				return 1
			fi
			grub_cfg=$(chroot "$image_root" readlink -f "${candidate#"$image_root"}") || return 1
			[[ "$grub_cfg" == "$esp_path"/EFI/*/grub.cfg ]] || {
				echo "Unexpected EFI GRUB configuration target $grub_cfg" | tee "$log_output" >&2
				return 1
			}
		done
	fi
	if [[ "$grub_cfg" == "$esp_path"/* && -f "$image_root$grub_cfg" ]] &&
		! grep -q '^### BEGIN /etc/grub.d/' "$image_root$grub_cfg"; then
		echo "Refusing to replace unrecognized EFI GRUB configuration $grub_cfg" | tee "$log_output" >&2
		if [ -n "$missing_target" ]; then
			echo "Missing $missing_target; restore the distribution-provided /etc/grub2-efi.cfg link in the image and retry" | tee "$log_output" >&2
		fi
		return 1
	fi
	grub_cfg=${grub_cfg:-$missing_target}
	if [ -z "$grub_cfg" ]; then
		echo "No grub.cfg destination found for grub2-mkconfig" | tee "$log_output" >&2
		return 1
	fi
	if chroot "$image_root" "$generator" --help | grep -q -- '--update-bls-cmdline'; then
		grub_args+=(--update-bls-cmdline)
	fi
	chroot "$image_root" "$generator" "${grub_args[@]}" -o "$grub_cfg" 2>&1 | tee "$log_output"
	return "${PIPESTATUS[0]}"
}

function modify_grub_cfg() (
	local image_root=$1
	local boot_part boot_part_source fs generator config candidate resolved esp_mount boot_mount guest_etc guest_mount=
	local -a mounts=() binds=()

	boot_mount=$(guest_path "$image_root" /boot) || return 1
	if [[ "${boot_mount%/}" == "$image_root" ]]; then
		echo "Guest /boot resolves to the root mountpoint" | tee "$log_output" >&2
		return 1
	fi
	resolve_boot_partition "$image_root" || return 1
	# Unwind just the mounts acquired here, including on a partial setup failure.
	trap 'status=$?
		for ((i=${#mounts[@]}-1; i>=0; i--)); do
			if ! umount "${mounts[i]}"; then
				echo "Failed to unmount ${mounts[i]}" | tee "$log_output" >&2
				[ "$status" -ne 0 ] || status=1
			fi
		done
		exit "$status"' EXIT

	if [ -n "$boot_part" ]; then
		if [ ! -b "$boot_part" ]; then
			echo "Boot partition $boot_part not found or is not a block device" | tee "$log_output" >&2
			[ "$boot_part_source" = default ] || return 1
		else
			mount "$boot_part" "$boot_mount" 2>&1 | tee "$log_output"
			if [ "${PIPESTATUS[0]}" -eq 0 ]; then
				mounts+=("$boot_mount")
			elif [ "$boot_part_source" != default ]; then
				echo "Failed to mount $boot_part on $boot_mount" | tee "$log_output" >&2
				return 1
			fi
		fi
	fi

	# Discover the generator before requiring its bind targets. A minimal
	# guest can have a directly mountable ESP but no shell or /proc directory.
	generator=
	if [[ -e "$image_root/bin/sh" || -L "$image_root/bin/sh" ]]; then
		generator=$(chroot "$image_root" /bin/sh -c 'command -v grub2-mkconfig || command -v update-grub || :') || generator=
	fi
	if [ -z "$generator" ]; then
		for candidate in /usr/sbin/grub2-mkconfig /usr/sbin/update-grub; do
			resolved=$(guest_path "$image_root" "$candidate") || return 1
			if [[ -f "$resolved" && -x "$resolved" ]]; then
				generator=$candidate
				break
			fi
		done
	fi
	# An fstab mount can name accounts known only to the guest. Give its
	# mount utility the validated device through /dev, including on guests
	# without GRUB. Minimal images can still mount the ESP from the imager.
	if [[ -z "$efifs_uuid" && -z "$efi_dev" && -d "$image_root/dev" ]]; then
		guest_mount=$(chroot "$image_root" /bin/sh -c 'command -v mount' 2>/dev/null) || guest_mount=
	fi
	if [ -n "$generator" ]; then
		binds=(/dev /proc /sys)
	elif [ -n "$guest_mount" ]; then
		binds=(/dev)
	fi
	for fs in "${binds[@]}"; do
		mount -o bind "$fs" "$image_root$fs" 2>&1 | tee "$log_output"
		[ "${PIPESTATUS[0]}" -eq 0 ] || return 1
		mounts+=("$image_root$fs")
	done
	esp_mount=$(guest_path "$image_root" /boot/efi) || return 1
	mount_efi "$image_root" "$esp_mount" "$guest_mount" || return 1
	mounts+=("$esp_mount")

	if [ -z "$generator" ]; then
		config=$(find -H "$boot_mount" "$esp_mount" -name grub.cfg -print -quit) || return 1
		# find does not descend through guest directory links.
		if [[ -z "$config" ]]; then
			for candidate in /boot/grub/grub.cfg /boot/grub2/grub.cfg /etc/default/grub; do
				resolved=$(guest_path "$image_root" "$candidate") || return 1
				if [[ -f "$resolved" ]]; then
					config=$candidate
					break
				fi
			done
		fi
		guest_etc=$(guest_path "$image_root" /etc) || return 1
		if [[ -n "$config" || -e "$guest_etc/grub2-efi.cfg" ||
			-L "$guest_etc/grub2-efi.cfg" || -e "$guest_etc/grub2.cfg" || -L "$guest_etc/grub2.cfg" ]]; then
			echo "Guest GRUB configuration exists but no supported generator is installed" | tee "$log_output" >&2
			return 1
		fi
		echo "Guest has no GRUB generator or configuration; skipping GRUB and EFI updates" | tee "$log_output"
		return 0
	fi
	echo "Updating grub configuration" | tee "$log_output"
	regenerate_grub_cfg "$image_root" "$generator" "$esp_mount" "${boot_mount#"$image_root"}" || return $?
	create_efi_boot_entry "$esp_mount" && set_boot_order
)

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
	local esp_mount=$1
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
	shim_paths=$(find "$esp_mount/EFI" -mindepth 2 -maxdepth 2 -type f -iname "shim${shim_arch}.efi" 2>/dev/null | sort)
	if [ -z "$shim_paths" ]; then
		echo "No shim${shim_arch}.efi found under $esp_mount/EFI/*, skipping EFI boot entry creation" | tee $log_output
		return 0
	fi
	# UEFI loader paths start at the partition root, even when the guest
	# mounts a subdirectory of the ESP at /boot/efi.
	local device_id mounted_esp
	device_id=$(lsblk -dnro MAJ:MIN "$efi_dev") && [[ -n "$device_id" ]] &&
		mounted_esp=$(findmnt -nro FSROOT,MAJ:MIN --mountpoint "$esp_mount") &&
		[[ "$mounted_esp" == "/ $device_id" ]] || {
		echo "Cannot create a firmware entry for $esp_mount without a whole-partition EFI mount of $efi_dev" | tee "$log_output" >&2
		return 1
	}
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

	if ! esp_part_num=$(lsblk -dnro PARTN "$efi_dev") || [[ ! "$esp_part_num" =~ ^[1-9][0-9]*$ ]]; then
		echo "Could not determine ESP partition number for $efi_dev" | tee "$log_output" >&2
		return 1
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
	local image_root=$1
	local mountpoint=$2 guest_mount=${3:-} spec identifier fstype options fstab previous_id current_id status
	local -a mount_args=() mount_cmd=(mount)
	local target=$mountpoint

	if [ -n "$efifs_uuid" ]; then
		efi_dev=$(resolve_device_on_disk UUID "$efifs_uuid" "$image_disk") || return 1
	elif [ -z "$efi_dev" ]; then
		fstab=$(guest_path "$image_root" /etc/fstab) || return 1
		guest_fstab_entry "$image_root" "$fstab" /boot/efi spec fstype options &&
			[[ -n "$spec" && -n "$fstype" ]] || {
			echo "Cannot identify /boot/efi in $image_root/etc/fstab" | tee "$log_output" >&2
			return 1
		}
		case "$spec" in
			/dev/disk/by-uuid/*|/dev/disk/by-label/*|/dev/disk/by-partuuid/*|/dev/disk/by-partlabel/*|UUID=*|LABEL=*|PARTUUID=*|PARTLABEL=*)
				identifier=$(fstab_identifier "$spec" "$image_root/etc/fstab" /boot/efi) || return 1
				efi_dev=$(resolve_device_on_disk "${identifier%%=*}" "${identifier#*=}" "$image_disk") || return 1 ;;
			/dev/*)
				efi_dev=$(readlink -e -- "$spec") && device_is_on_disk "$efi_dev" "$image_disk" || {
					echo "EFI filesystem $spec is not exclusively backed by image disk $image_disk" | tee "$log_output" >&2
					return 1
				} ;;
			*) echo "Unsupported /boot/efi source $spec" | tee "$log_output" >&2; return 1 ;;
		esac
		mount_args=(-t "$fstype" -o "${options:-defaults}")
	fi
	# Supply both endpoints so mount cannot resolve a stale fstab alias again.
	[[ "${mountpoint%/}" == "$image_root/"* ]] || {
		echo "Invalid EFI mountpoint $mountpoint" | tee "$log_output" >&2
		return 1
	}
	mkdir -p "$mountpoint" || return 1
	previous_id=$(findmnt -nro ID --target "$mountpoint") || return 1
	if [[ -n "$guest_mount" ]]; then
		mount_cmd=(chroot "$image_root" "$guest_mount")
		target=${mountpoint#"$image_root"}
	fi
	"${mount_cmd[@]}" "${mount_args[@]}" "$efi_dev" "$target" 2>&1 | tee "$log_output"
	status=${PIPESTATUS[0]}
	if (( status != 0 )); then
		# mount can attach the filesystem before a post-mount operation fails.
		if current_id=$(findmnt -nro ID --mountpoint "$mountpoint") && [[ "$current_id" != "$previous_id" ]]; then
			umount "$mountpoint" || echo "Failed to unmount $mountpoint" | tee "$log_output" >&2
		fi
	fi
	return "$status"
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

function modify_grub_template() {
	local cmdline_suffix_pattern='^([[:space:]]+#.*)?[[:space:]]*$'
	local quoted_cmdline cmdline_end cmdline_suffix

	if [ ! -f "/mnt/etc/default/grub" ]; then
		return 0
	fi
	new_grub_template="/mnt/grub_default"
	echo > $new_grub_template
	cmdline_found=
	serial_found=
	terminal_found=
	while read -r tmp; do
		if [[ "$tmp" =~ ^\ *# ]]; then
			echo "$tmp" >> $new_grub_template
		else
			if [[ "$tmp" =~ GRUB_CMDLINE_LINUX= ]]; then
				first_console_set=
				second_console_set=
				if [ -z "$cmdline_found" ]; then
					# ensure console is set
					echo -n "GRUB_CMDLINE_LINUX=\"" >> $new_grub_template
					# Strip the assignment prefix
					cmdline_args=${tmp#*GRUB_CMDLINE_LINUX=}
					quoted_cmdline=$cmdline_args
					cmdline_args=${cmdline_args#\"}
					cmdline_args=${cmdline_args%\"}
					if [[ "$quoted_cmdline" == \"* ]]; then
						for ((cmdline_end=1; cmdline_end<${#quoted_cmdline}; cmdline_end++)); do
							[[ "${quoted_cmdline:cmdline_end:1}" == '"' ]] || continue
							cmdline_suffix=${quoted_cmdline:cmdline_end+1}
							[[ "$cmdline_suffix" =~ $cmdline_suffix_pattern ]] || continue
							# Parse without executing: inner quotes in substitutions do not
							# complete the assignment, even when followed by a hash.
							if bash -n <<< "GRUB_CMDLINE_LINUX=${quoted_cmdline:0:cmdline_end+1}" 2>/dev/null; then
								cmdline_args=${quoted_cmdline:1:cmdline_end-1}
								break
							fi
						done
					fi
					for i in $(echo $cmdline_args); do
						kernel_arg=$(echo $i|grep console)
						if [ ! -z "$kernel_arg" ]; then
							if [ -z "$first_console_set" ]; then
								echo -n "console=tty0 " >> $new_grub_template
								first_console_set=true
							elif [ -z "$second_console_set" ]; then
								echo -n "console=$serial_port " >> $new_grub_template
								second_console_set=true
							else
								echo -n "$kernel_arg " >> $new_grub_template
							fi
						else
							echo -n "$i " >> $new_grub_template
						fi
					done
					# parsed grub cmdline for linux and didnt find any console specified, add it
					if [ -z "$first_console_set" ]; then
						echo -n "console=tty0 " >> $new_grub_template
						first_console_set=true
					fi
					if [ -z "$second_console_set" ]; then
						echo -n "console=$serial_port,115200" >> $new_grub_template
						second_console_set=true
					fi
					echo "\"" >> $new_grub_template
					cmdline_found="started"
				fi
			elif [[ "$tmp" =~ GRUB_TERMINAL ]]; then
				if [ -z "$terminal_found" ]; then
					echo "GRUB_TERMINAL=serial" >> $new_grub_template
					terminal_found=true
				fi
			elif [[ "$tmp" =~ GRUB_SERIAL_COMMAND ]]; then
				if [ -z "$serial_found" ]; then
					echo "GRUB_SERIAL_COMMAND=\"serial --speed=115200 --unit=$serial_port_num --word=8 --parity=no --stop=1\"" >> $new_grub_template
					serial_found=true
				fi
			else
				echo "$tmp" >> $new_grub_template
			fi
		fi
	done < "/mnt/etc/default/grub"
	# done parsing the file, didn't find the grub args
	if [ -z "$cmdline_found" ]; then
		echo "GRUB_CMDLINE_LINUX=\"console=tty0 console=$serial_port,115200\"" >> $new_grub_template
	fi
	if [ -z "$serial_found" ]; then
		echo "GRUB_SERIAL_COMMAND=\"serial --speed=115200 --unit=$serial_port_num --word=8 --parity=no --stop=1\"" >> $new_grub_template
	fi
	if [ -z "$terminal_found" ]; then
		echo "GRUB_TERMINAL=serial" >> $new_grub_template
	fi
	cat $new_grub_template > /mnt/etc/default/grub
}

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
		"ds=nocloud;s="*|"ds=nocloud-net;s="*)
			cloud_init_url=${argument#*;s=}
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

# Writes the downloaded image to image_disk and returns qemu-img's status, not tee's.
function write_image_to_disk() {
	# OCI registries serve blobs at .../blobs/sha256:<hash>, so the downloaded
	# image can be named sha256:<hash>. qemu-img parses the text before a colon
	# as a protocol and fails with "Unknown protocol 'sha256'", so anchor a
	# bare filename to the working directory.
	local image_path=$file
	case "$image_path" in
		/* | ./*) ;;
		*) image_path="./$image_path" ;;
	esac
	echo "Imaging $file to $image_disk" | tee $log_output
	qemu-img convert -p -O raw -S 0 "$image_path" "$image_disk" 2>&1 | tee $log_output
	local ret=${PIPESTATUS[0]}
	if [ $ret -ne 0 ]; then
		echo "Imaging failed $ret" | tee $log_output
	fi
	return $ret
}

function main() {

	get_serial_port
	# look for a distro and version (and release for centos)
	#  image_distro_name=ubuntu
	#  image_distro_version=20.04
	# or a url for a disk image (and a sha256 optionally)
	#  image_url=<url>
	#  image_sha=[sha1/sha256/sha384/sha512]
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
		verify_sha $image_sha
		if [ $? -ne 0 ]; then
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

	write_image_to_disk || return $?

	sgdisk -epv $image_disk 2>&1 | tee $log_output
	partprobe $image_disk 2>&1 | tee $log_output
	for cmd in pvscan vgscan lvscan
	do
		$cmd | tee $log_output
		udevadm settle | tee $log_output
	done
	if [ ! -z "$rootfs_uuid" -o ! -z "$rootfs_label" ]; then
		# find the root partition/volume
		get_root_dev || return 1
		echo "Root device [$root_dev]" | tee $log_output
		if [ -b "$root_dev" ]; then
			mount "$root_dev" /mnt 2>&1 | tee "$log_output"
			[ "${PIPESTATUS[0]}" -eq 0 ] || return 1
			if [ "${update_grub_template}" == "yes" ]; then
				echo "Updating grub template" | tee $log_output
				modify_grub_template
			fi
			if [ "${update_grub_cfg}" == "yes" ]; then
				echo "Updating grub cfg" | tee $log_output
				if ! modify_grub_cfg /mnt; then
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
			[ "${PIPESTATUS[0]}" -eq 0 ] || return 1
			expand_root_fs
		else
			echo "Resolved root device $root_dev is no longer a block device" | tee "$log_output" >&2
			return 1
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
