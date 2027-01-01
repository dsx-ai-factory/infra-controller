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
set -u

# The Ubuntu imager tests also use jq, util-linux findmnt and flock, and dpkg-realpath.
# Requires GNU bash 4.3 or newer: the script under test uses `local -n`
# namerefs, which Apple's default /bin/bash 3.2 does not support.

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
script_under_test="$script_dir/disk_imaging.sh"
temp_dir=$(mktemp -d)
trap 'rm -rf "$temp_dir"' EXIT

source "$script_under_test"

log_output="$temp_dir/disk-imaging.log"
configure_curl_args
mock_blkid_status=0
mock_blkid_stdout=
mock_blkid_stderr=
mock_lsblk_scan=
mock_lsblk_esp_disk=

fail() {
	echo "FAIL: $1" >&2
	exit 1
}

assert_eq() {
	local description=$1
	local expected=$2
	local actual=$3

	if [ "$actual" != "$expected" ]; then
		fail "$description: expected [$expected], got [$actual]"
	fi
}

# Verifies authentication config files are owner-only so credentials are not
# exposed to other local users.
assert_file_mode_600() {
	local description=$1
	local file=$2

	if [ -z "$(find "$file" -maxdepth 0 -perm 600 2>/dev/null)" ]; then
		fail "$description: $file is not mode 600"
	fi
}

assert_log_contains() {
	local expected=$1

	if ! grep -Fq -- "$expected" "$log_output"; then
		fail "log does not contain [$expected]"
	fi
}

echo "serial port probes only write to character devices"
run_serial_port_tests() (
	local original_function serial_port_function serial_dir scenario port
	local working_serial_ports=
	original_function=$(declare -f get_serial_port)
	# Called by get_serial_port after rebinding its paths below.
	# shellcheck disable=SC2329
	uname() { echo x86_64; }
	for scenario in missing regular console; do
		serial_dir="$temp_dir/serial-$scenario"
		mkdir -p "$serial_dir"
		printf '%s\n' Supermicro >"$serial_dir/vendor"
		ln -s /dev/null "$serial_dir/console"
		if [ "$scenario" != console ]; then
			ln -s /dev/null "$serial_dir/ttyS0"
		fi
		if [ "$scenario" == regular ]; then
			printf '%s\n' 'keep this file' >"$serial_dir/ttyS1"
		fi
		# Rebind device and vendor paths without changing /dev/null redirects.
		serial_port_function=${original_function//\/dev\/\$test_port/$serial_dir/\$test_port}
		serial_port_function=${serial_port_function//\/dev\/\$serial_port/$serial_dir/\$serial_port}
		serial_port_function=${serial_port_function//\/sys\/class\/dmi\/id\/sys_vendor/$serial_dir/vendor}
		eval "$serial_port_function"
		get_serial_port >"$serial_dir/output" || exit 1
		if [ "$scenario" == console ]; then
			assert_eq "$scenario working ports" "" "$working_serial_ports"
			assert_eq "$scenario selected port" console "$serial_port"
		else
			assert_eq "$scenario working ports" ttyS0 "$working_serial_ports"
			assert_eq "$scenario selected port" ttyS0 "$serial_port"
		fi
		for port in ttyS0 ttyS1 ttyAMA0; do
			if [ "$scenario" == regular ] && [ "$port" == ttyS1 ]; then
				assert_eq "regular file is unchanged" 'keep this file' "$(cat "$serial_dir/$port")"
			elif [ "$scenario" == console ] || [ "$port" != ttyS0 ]; then
				if [ -e "$serial_dir/$port" ] || [ -L "$serial_dir/$port" ]; then
					fail "$scenario created $port"
				fi
			fi
		done
	done
)
run_serial_port_tests || exit $?

set_blkid_result() {
	mock_blkid_status=$1
	mock_blkid_stdout=$2
	mock_blkid_stderr=$3
	: >"$log_output"
}

blkid() {
	printf '%s\n' "$@" >"$temp_dir/blkid-args"
	printf '%s' "$mock_blkid_stdout"
	printf '%s' "$mock_blkid_stderr" >&2
	return "$mock_blkid_status"
}

lsblk() {
	case "$2:${3-}" in
		NAME,SIZE,TYPE:)
			printf '%s\n' "$mock_lsblk_scan"
			;;
		PARTTYPE:*)
			if [ "${3-}" == "$mock_lsblk_esp_disk" ]; then
				printf '%s\n' "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
			else
				printf '%s\n' "0fc63daf-8483-4772-8e79-3d69d8477de4"
			fi
			;;
		MAJ:MIN:/dev/target)
			printf '%s\n' "259:0"
			;;
		MAJ:MIN,TYPE:/dev/targetp1)
			printf '%s\n' "259:1 part" "259:0 disk"
			;;
		MAJ:MIN,TYPE:/dev/targetp2)
			printf '%s\n' "259:2 part" "259:0 disk"
			;;
		MAJ:MIN,TYPE:/dev/targetp16)
			printf '%s\n' "259:16 part" "259:0 disk"
			;;
		MAJ:MIN,TYPE:/dev/otherp1)
			printf '%s\n' "259:9 part" "259:8 disk"
			;;
		*)
			return 1
			;;
	esac
}

declare -a devices

echo "no match"
set_blkid_result 2 "" ""
devices=(stale)
find_devices_by_identifier UUID missing devices ||
	fail "silent no-match lookup failed"
assert_eq "silent no-match device count" 0 "${#devices[@]}"
if resolve_device_on_disk UUID missing /dev/target >/dev/null 2>&1; then
	fail "post-image resolver accepted a missing identifier"
fi
assert_log_contains "No device found with UUID=missing"

echo "target disk"
set_blkid_result 0 "/dev/targetp1" ""
resolved=$(resolve_device_on_disk UUID root /dev/target) ||
	fail "target-disk identifier was rejected"
assert_eq "resolved target device" "/dev/targetp1" "$resolved"

echo "another disk"
set_blkid_result 0 "/dev/otherp1" ""
if check_identifier_conflicts LABEL cloudimg-rootfs /dev/target >/dev/null 2>&1; then
	fail "off-target identifier was accepted"
fi
assert_log_contains \
	"Device /dev/otherp1 with LABEL=cloudimg-rootfs is not exclusively backed by image disk /dev/target"

echo "duplicate matches"
set_blkid_result 0 $'/dev/targetp1\n/dev/targetp2' ""
if resolve_device_on_disk UUID duplicate /dev/target >/dev/null 2>&1; then
	fail "duplicate identifiers were accepted"
fi
assert_log_contains \
	"Expected exactly one device with UUID=duplicate, found 2: /dev/targetp1 /dev/targetp2"

echo "successful lookup with warning"
set_blkid_result 0 "/dev/targetp1" "blkid warning"
devices=()
find_devices_by_identifier UUID root devices >/dev/null 2>&1 ||
	fail "successful lookup with a warning was rejected"
assert_eq "warning lookup device count" 1 "${#devices[@]}"
assert_eq "warning lookup device" "/dev/targetp1" "${devices[0]}"
assert_log_contains "blkid warning while looking up UUID=root: blkid warning"

echo "success without output"
set_blkid_result 0 "" ""
if find_devices_by_identifier UUID root devices >/dev/null 2>&1; then
	fail "successful empty lookup was accepted"
fi
assert_log_contains "blkid returned success without a device for UUID=root"

echo "no-match status with diagnostics"
set_blkid_result 2 "" "unexpected diagnostic"
if find_devices_by_identifier UUID root devices >/dev/null 2>&1; then
	fail "status 2 with diagnostics was accepted as no-match"
fi
assert_log_contains "stderr=unexpected diagnostic"

echo "unexpected command failure"
set_blkid_result 4 "" "command failed"
if find_devices_by_identifier UUID root devices >/dev/null 2>&1; then
	fail "unexpected blkid failure was accepted"
fi
assert_log_contains \
	"blkid failed while looking up UUID=root with status 4: stdout=<empty>; stderr=command failed"

assert_parsed_argument() {
	local argument=$1
	local variable_name=$2
	local expected=$3

	printf -v "$variable_name" '%s' "unparsed"
	parse_kernel_cmdline_argument "$argument" ||
		fail "argument was not recognized: $argument"
	assert_eq "$argument" "$expected" "${!variable_name}"
}

echo "kernel command-line arguments"
image_disk=unchanged-disk
assert_parsed_argument \
	'image_url=https://images.example/image.qcow2?token=a=b-image_disk' \
	image_url \
	'https://images.example/image.qcow2?token=a=b-image_disk'
assert_eq "image_url does not alter image_disk" "unchanged-disk" "$image_disk"

image_url=unchanged-url
assert_parsed_argument \
	'image_disk=/dev/disk/by-id/foo=bar-image_url' \
	image_disk \
	'/dev/disk/by-id/foo=bar-image_url'
assert_eq "image_disk does not alter image_url" "unchanged-url" "$image_url"

assert_parsed_argument 'image_sha=sha=value' image_sha 'sha=value'
assert_parsed_argument 'image_auth_type=Bearer' image_auth_type 'Bearer'
assert_parsed_argument 'image_auth_token=token=value' image_auth_token 'token=value'
assert_parsed_argument 'image_distro_name=UbUnTu' distro_name 'ubuntu'
assert_parsed_argument 'image_distro_version=24.04' distro_version '24.04'
assert_parsed_argument 'image_distro_release=server' distro_release 'server'
assert_parsed_argument 'rootfs_uuid=root=value' rootfs_uuid 'root=value'
assert_parsed_argument 'rootfs_label=root-label' rootfs_label 'root-label'
assert_parsed_argument 'bootfs_uuid=boot=value' bootfs_uuid 'boot=value'
assert_parsed_argument 'efifs_uuid=efi=value' efifs_uuid 'efi=value'
assert_parsed_argument 'update_grub_template=yes' update_grub_template 'yes'
assert_parsed_argument 'update_grub_cfg=yes' update_grub_cfg 'yes'
assert_eq "default root expansion" yes "$expand_rootfs"
assert_eq "default EFI registration" yes "$create_efi_entry"
assert_parsed_argument 'expand_rootfs=no' expand_rootfs no
assert_parsed_argument 'create_efi_entry=no' create_efi_entry no
assert_parsed_argument 'expand_rootfs=yes' expand_rootfs yes
assert_parsed_argument 'create_efi_entry=yes' create_efi_entry yes
assert_parsed_argument \
	'ds=nocloud;s=https://cloud.example/data?token=a=b' \
	cloud_init_url \
	'https://cloud.example/data?token=a=b'
assert_parsed_argument \
	'ds=nocloud-net;s=https://cloud.example/data?token=c=d' \
	cloud_init_url \
	'https://cloud.example/data?token=c=d'
for argument in \
	'ds=nocloud;s=https://cloud.example/seed/?token=a=b;h=qa-node;i=qa-instance' \
	'ds=nocloud-net;s=https://cloud.example/seed/?token=a=b;' \
	'ds=nocloud-net;seedfrom=https://cloud.example/seed/?token=a=b;h=qa-node' \
	'ds=nocloud;h=qa-node;i=qa-instance;s=https://cloud.example/seed/?token=a=b'; do
	assert_parsed_argument "$argument" cloud_init_url 'https://cloud.example/seed/?token=a=b'
done
cloud_init_url=unchanged-seed
if parse_kernel_cmdline_argument 'ds=nocloud;h=qa-node;i=qa-instance'; then
	fail "NoCloud argument without a seed URL was accepted"
fi
assert_eq "NoCloud argument without a seed URL leaves cloud_init_url unchanged" "unchanged-seed" "$cloud_init_url"

forge_test_user=
forge_test_pass=
parse_kernel_cmdline_argument \
	'create_forge_test_user=tester:pass:word=value' ||
	fail "test-user argument was not recognized"
assert_eq "test-user name" "tester" "$forge_test_user"
assert_eq "test-user password preserves delimiters" "pass:word=value" "$forge_test_pass"

image_url=unchanged-url
image_disk=unchanged-disk
if parse_kernel_cmdline_argument \
	'other=image_disk=/dev/disk/by-id/foo-image_url'; then
	fail "unknown argument was accepted"
fi
assert_eq "unknown argument leaves image_url unchanged" "unchanged-url" "$image_url"
assert_eq "unknown argument leaves image_disk unchanged" "unchanged-disk" "$image_disk"

echo "bootdisk selection"
mock_lsblk_scan=$'/dev/vda 10737418240 disk'
mock_lsblk_esp_disk=
image_disk=
find_bootdisk
assert_eq "blank sole virtio disk is selected" "/dev/vda" "$image_disk"

mock_lsblk_scan=$'/dev/sda 21474836480 disk\n/dev/nvme0n1 10737418240 disk'
mock_lsblk_esp_disk=/dev/sda
image_disk=
find_bootdisk
assert_eq "EFI disk wins over the deterministic order" "/dev/sda" "$image_disk"

mock_lsblk_scan=$'/dev/sda 10737418240 disk\n/dev/nvme0n1 21474836480 disk'
mock_lsblk_esp_disk=
image_disk=
find_bootdisk
assert_eq "version-sorted name order is preserved without EFI" "/dev/nvme0n1" "$image_disk"

mock_lsblk_scan=$'/dev/mmcblk0 8589934592 disk\n/dev/nvme0n1 21474836480 disk'
mock_lsblk_esp_disk=
image_disk=
find_bootdisk
assert_eq "fallback skips non-selector disks such as eMMC" "/dev/nvme0n1" "$image_disk"

mock_lsblk_scan=$'/dev/vda 10737418240 disk'
mock_lsblk_esp_disk=
image_disk=smallest
find_bootdisk
assert_eq "smallest selector picks the sole disk" "/dev/vda" "$image_disk"

mock_lsblk_scan=
mock_lsblk_esp_disk=
for image_disk in "" smallest; do
	if ( find_bootdisk ) >/dev/null 2>&1; then
		fail "bootdisk selection accepted an empty disk inventory"
	fi
	assert_log_contains "No disks detected or specified"
done

mock_lsblk_scan='/dev/mmcblk0 8589934592 disk'
image_disk=
if ( find_bootdisk ) >/dev/null 2>&1; then
	fail "bootdisk selection accepted an unsupported fallback disk"
fi
assert_log_contains "Boot drive not detected or specified"

# Validates the explicit-destination curl contract and creates synthetic output
# only for a valid invocation so pipeline status masking cannot hide a failure.
curl() {
	local destination=
	local destination_count=0
	local request=
	local request_count=0

	# Accept the production command's fixed transport options while rejecting
	# remote naming, malformed operands, and unrelated arguments.
	while [ "$#" -gt 0 ]; do
		case "$1" in
			--retry|--proto-redir)
				if [ "$#" -lt 2 ]; then
					return 2
				fi
				shift 2
				continue
				;;
			--fail|--retry-all-errors|-k|-L)
				shift
				continue
				;;
			-O|--remote-name)
				return 2
				;;
			--output)
				if [ "$#" -lt 2 ]; then
					return 2
				fi
				shift
				destination=$1
				destination_count=$((destination_count + 1))
				;;
			http://*|https://*)
				request=$1
				request_count=$((request_count + 1))
				;;
			*)
				return 2
				;;
		esac
		shift
	done

	if [ "$destination_count" -ne 1 ] || [ "$request_count" -ne 1 ]; then
		return 2
	fi

	# Publish captures and output only after the complete invocation validates.
	printf '%s' "$request" >"$temp_dir/curl-request"
	printf '%s' "$destination" >"$temp_dir/curl-destination"
	printf '%s\n' "synthetic image content" >"$destination"
}

# Exercises production filename selection and download wiring in an isolated
# directory so the test cannot create image files in the repository.
run_download_tests() (
	local -a descriptions=()
	local -a urls=()
	local -a initial_files=()
	local -a expected_files=()
	local actual_request
	local actual_destination
	local index
	local download_dir="$temp_dir/downloads"

	mkdir "$download_dir"
	cd "$download_dir" || fail "could not enter temporary download directory"

	# A query-free URL retains the path basename used by existing callers.
	descriptions+=("query-free URL")
	urls+=("https://images.example/os/image.qcow2")
	initial_files+=("")
	expected_files+=("image.qcow2")

	# A simple query remains part of the request but not the local filename.
	descriptions+=("simple query")
	urls+=("https://images.example/os/image.qcow2?token=synthetic")
	initial_files+=("")
	expected_files+=("image.qcow2")

	# A slash in the query cannot be interpreted as part of the local path.
	descriptions+=("slash in query")
	urls+=("https://images.example/os/image.qcow2?token=segment/part")
	initial_files+=("")
	expected_files+=("image.qcow2")

	# A distro-selected name remains authoritative for checksum lookup.
	descriptions+=("preselected distro filename")
	urls+=("https://images.example/releases/source.img")
	initial_files+=("checksum-selected.img")
	expected_files+=("checksum-selected.img")

	for index in "${!urls[@]}"; do
		echo "download: ${descriptions[$index]}"
		file=${initial_files[$index]}
		rm -f "$temp_dir/curl-request" \
			"$temp_dir/curl-destination"

		# Invoke the production path that selects the filename and calls curl.
		curl_url "${urls[$index]}"
		actual_request=$(<"$temp_dir/curl-request")
		actual_destination=$(<"$temp_dir/curl-destination")

		# The full request and selected destination must agree with the file
		# subsequently consumed by checksum verification and conversion.
		assert_eq \
			"${descriptions[$index]} selected filename" \
			"${expected_files[$index]}" \
			"$file"
		assert_eq \
			"${descriptions[$index]} request URL" \
			"${urls[$index]}" \
			"$actual_request"
		assert_eq \
			"${descriptions[$index]} curl destination" \
			"$file" \
			"$actual_destination"
		if [ ! -f "$file" ]; then
			fail "${descriptions[$index]} did not create [$file]"
		fi
		assert_eq \
			"${descriptions[$index]} downloaded content" \
			"synthetic image content" \
			"$(<"$file")"
		rm -f "$file"
	done
)

run_download_tests || exit $?

echo "image auth header construction"
image_url="https://images.example/image.qcow2"

image_auth_token=""
image_auth_type=""
build_image_auth_args
assert_eq "no-token auth arg count" "0" "${#image_auth[@]}"
assert_eq "no-token header file" "" "$image_auth_header_file"

image_auth_token="my-token"
image_auth_type=""
build_image_auth_args
assert_eq "default auth type" "Bearer" "$image_auth_type"
assert_eq "auth arg count" "2" "${#image_auth[@]}"
assert_eq "auth flag" "-K" "${image_auth[0]}"
assert_eq "auth config file argument matches the header file" \
	"$image_auth_header_file" "${image_auth[1]}"
assert_file_mode_600 "auth header file" "$image_auth_header_file"
assert_eq "auth header file content" \
	'header = "Authorization: Bearer my-token"' "$(<"$image_auth_header_file")"
rm -f "$image_auth_header_file"

image_auth_token="my-token"
image_auth_type="Basic"
build_image_auth_args
assert_eq "explicit auth type is not overridden" "Basic" "$image_auth_type"
assert_eq "basic auth header file content" \
	'header = "Authorization: Basic my-token"' "$(<"$image_auth_header_file")"
rm -f "$image_auth_header_file"

image_auth_type="Token"
build_image_auth_args
assert_eq "token auth header file content" \
	'header = "Authorization: Token my-token"' "$(<"$image_auth_header_file")"
rm -f "$image_auth_header_file"

echo "image auth header escaping"
# A token containing curl config-file special characters: a double quote and
# a backslash. If these are not escaped, the config file either breaks curl's
# quoted-value parsing or changes the header curl actually sends.
image_auth_token='weird"token\with-specials'
image_auth_type="Bearer"
build_image_auth_args
assert_eq "escaped header file content" \
	'header = "Authorization: Bearer weird\"token\\with-specials"' \
	"$(<"$image_auth_header_file")"
rm -f "$image_auth_header_file"

echo "image auth header file creation failure"
# mktemp failing (e.g. a full or read-only /tmp) must stop the download
# rather than silently falling back to an unauthenticated fetch.
mktemp() {
	return 1
}
image_auth_token="my-token"
image_auth_type="Bearer"
if build_image_auth_args; then
	fail "build_image_auth_args accepted a failed mktemp"
fi
assert_eq "failed mktemp leaves auth empty" "0" "${#image_auth[@]}"
unset -f mktemp

echo "image auth header file cleanup when a later step fails"
# mktemp can succeed while chmod or the write still fails (e.g. a quota or a
# filesystem that rejects the mode change). The partially-created file must
# not be left behind.
known_auth_file="$temp_dir/chmod-fail-header"
mktemp() {
	: >"$known_auth_file"
	printf '%s\n' "$known_auth_file"
}
chmod() {
	return 1
}
image_auth_token="my-token"
image_auth_type="Bearer"
if build_image_auth_args; then
	fail "build_image_auth_args accepted a failed chmod"
fi
assert_eq "chmod failure clears the header file variable" "" "$image_auth_header_file"
if [ -e "$known_auth_file" ]; then
	fail "build_image_auth_args left the temp file behind after chmod failed"
fi
unset -f chmod
unset -f mktemp

echo "curl_url forwards the url and the auth config as separate arguments, never the raw token"
# curl_url pipes through tee, so curl runs in a subshell: capture its
# arguments via a file rather than a variable, which would not survive
# back to this shell.
mock_curl_args_file="$temp_dir/curl_args"
# Records curl's argument vector outside the pipeline subshell for assertions.
curl() {
	printf '%s\n' "$@" >"$mock_curl_args_file"
	return 0
}
# Reloads the recorded argument vector without changing argument boundaries.
read_mock_curl_args() {
	mock_curl_args=()
	while IFS= read -r line; do
		mock_curl_args+=("$line")
	done <"$mock_curl_args_file"
}

file=
image_url="https://images.example/image.qcow2"
image_auth=()
curl_url "$image_url"
read_mock_curl_args
assert_eq "unauthenticated curl arg count" "10" "${#mock_curl_args[@]}"
assert_eq "unauthenticated curl treats HTTP errors as failures" "--fail" "${mock_curl_args[0]}"
assert_eq "unauthenticated curl output flag" "--output" "${mock_curl_args[7]}"
assert_eq "unauthenticated curl output filename" "$file" "${mock_curl_args[8]}"
assert_eq "unauthenticated curl url is the last argument" "$image_url" "${mock_curl_args[9]}"

file=
query_marker="synthetic-query-marker"
image_url="https://images.example/image.qcow2?token=$query_marker"
image_auth_token="my-token"
image_auth_type="Bearer"
build_image_auth_args

# Exercise the production announcement independently of main so no hardware
# discovery or imaging can run.
: >"$log_output"
announcement_stdout=$(announce_image_download)
assert_eq "download announcement stdout" "Downloading image" "$announcement_stdout"
case "$announcement_stdout" in
	*"$query_marker"*) fail "download announcement exposed the URL query on stdout" ;;
esac
if grep -Fq -- "$query_marker" "$log_output"; then
	fail "download announcement exposed the URL query in the imaging log"
fi

curl_url "$image_url" "${image_auth[@]}"
read_mock_curl_args
assert_eq "authenticated query selects the path filename" "image.qcow2" "$file"
assert_eq "authenticated curl arg count" "12" "${#mock_curl_args[@]}"
assert_eq "authenticated curl auth flag" "-K" "${mock_curl_args[7]}"
assert_eq "authenticated curl auth value is the header file, not the token" \
	"$image_auth_header_file" "${mock_curl_args[8]}"
assert_eq "authenticated curl output flag" "--output" "${mock_curl_args[9]}"
assert_eq "authenticated curl output filename" "$file" "${mock_curl_args[10]}"
assert_eq "authenticated curl url preserves the query" "$image_url" "${mock_curl_args[11]}"
for arg in "${mock_curl_args[@]}"; do
	case "$arg" in
		*my-token*) fail "token leaked into curl's argument list: $arg" ;;
	esac
done
rm -f "$image_auth_header_file"

# Isolate path bindings and download fixtures from the host filesystem.
echo "shared TLS policy for image, checksum, and cloud-init downloads"
run_tls_policy_tests() (
	local cloud_init_function
	cloud_init_function=$(declare -f add_cloud_init)
	eval "${cloud_init_function//\/mnt/$temp_dir/cloud-root}"
	mkdir -p "$temp_dir/tls-policy"
	cd "$temp_dir/tls-policy" || exit 1
	local distro_arch
	case "$(uname -m)" in
		x86_64) distro_arch=amd64 ;;
		aarch64) distro_arch=arm64 ;;
		*) distro_arch=$(uname -m) ;;
	esac
	curl() {
		printf '%s\n' request "$@" >>"$temp_dir/tls-args"
		printf '%064d *ubuntu-24.04-server-cloudimg-%s.img\n' 1 "$distro_arch" >shafile
	}
	local scenario expected argument
	for scenario in \
		'0|' \
		'5|insecure_tls=yes' \
		'0|insecure_tls=YES' \
		'0|insecure_tls=' \
		'0|insecure_tls=yes insecure_tls=no' \
		'5|insecure_tls=no insecure_tls=yes'; do
		expected=${scenario%%|*}
		insecure_tls=no
		for argument in ${scenario#*|}; do
			parse_kernel_cmdline_argument "$argument" || exit 1
		done
		: >"$temp_dir/tls-args"
		: >"$log_output"
		configure_curl_args >/dev/null 2>&1
		if [ "$expected" -ne 0 ]; then
			assert_log_contains 'insecure_tls=yes disables HTTPS certificate verification'
		fi
		file=
		curl_url https://images.example/image.qcow2 >/dev/null || exit 1
		distro_name=ubuntu
		distro_version=24.04
		get_distro_image >/dev/null || exit 1
		cloud_init_url=https://cloud.example/seed
		add_cloud_init >/dev/null || exit 1
		assert_eq "$scenario download count" 5 "$(grep -cx request "$temp_dir/tls-args")"
		assert_eq "$scenario insecure download count" "$expected" "$(grep -cx -- -k "$temp_dir/tls-args")"
	done
)
run_tls_policy_tests || exit $?

echo "cloud-init document URLs accept seed URLs with or without a trailing slash"
run_cloud_init_url_tests() (
	local cloud_init_function
	cloud_init_function=$(declare -f add_cloud_init)
	eval "${cloud_init_function//\/mnt/$temp_dir/cloud-url-root}"
	curl_download() {
		printf '%s\n' "$1" >>"$temp_dir/cloud-url-requests"
	}
	local seed_url expected_requests
	expected_requests=$(printf '%s\n' \
		https://cloud.example/seed/user-data \
		https://cloud.example/seed/meta-data \
		https://cloud.example/seed/network-config)
	for seed_url in https://cloud.example/seed https://cloud.example/seed/; do
		cloud_init_url=$seed_url
		: >"$temp_dir/cloud-url-requests"
		add_cloud_init >/dev/null || exit 1
		assert_eq "$seed_url document requests" "$expected_requests" \
			"$(cat "$temp_dir/cloud-url-requests")"
	done
)
run_cloud_init_url_tests || exit $?

# Use a regular file so the real whole-disk lock can be exercised safely.
test_disk="$temp_dir/test-disk"
: >"$test_disk"

# Replaces the host, disk, and mount operations that main uses so a test
# subshell can drive main's control flow. Callers define read() to supply the
# kernel arguments.
stub_main_host_operations() {
	# Start each fixture without identifiers or users left by parser tests.
	rootfs_uuid= rootfs_label= bootfs_uuid= efifs_uuid= forge_test_user= cloud_init_url=
	efibootmgr() { fail "unexpected firmware operation: $*"; }
	systemctl() { fail "unexpected systemctl call: $*"; }
	function [() {
		if [[ "$1" == -b ]]; then return 0; fi
		if [[ "$1" == '!' && "${2-}" == -b ]]; then return 1; fi
		builtin [ "$@"
	}
	get_serial_port() { :; }
	readlink() { printf '%s\n' "$test_disk"; }
	lsblk() {
		case "$1 $2" in
			"-dnro TYPE") echo disk ;;
			"-Jblo MAJ:MIN,TYPE,FSTYPE,SIZE,MODEL,SERIAL") echo '{"blockdevices":[{"maj:min":"8:0","type":"disk","size":4096}]}' ;;
			"-Jlo TYPE,MOUNTPOINTS"|"-Jlo TYPE") echo '{"blockdevices":[{"type":"disk","mountpoints":[]}]}' ;;
			*) return 1 ;;
		esac
	}
	precheck_image_identifiers() { :; }
	blockdev() { echo 4096; }
	qemu-img() {
		if [[ $1 == info ]]; then echo '{"format":"qcow2","virtual-size":4096}'; fi
	}
	pvs() { echo '{"report":[{"pv":[]}]}'; }
	vgchange() { return 1; }
	wipefs() { :; }
	write_image_to_disk() { :; }
	curl_url() { :; }
	sgdisk() { :; }
	partprobe() { :; }
	udevadm() { :; }
	get_root_dev() { root_dev=/dev/test1; }
	mount() { :; }
	umount() { printf '%s\n' "$*" >>"$temp_dir/unmounts"; }
	add_testing_user() { touch "$temp_dir/provisioning-continued"; }
}

echo "disk cleanup and activation use only complete volume groups on the target"
run_disk_cleanup_tests() (
	local row scenario status expected result calls="$temp_dir/cleanup-calls"
	local deactivate='vgchange -an --select vg_uuid=local'
	local activate='vgchange -aay --activationmode complete --devices /dev/test3 --select vg_uuid=image'
	local wipe="wipefs --all $test_disk"
	local probe="partprobe $test_disk"
	local wipe_steps="settle,$wipe,$probe,settle"
	local cleanup="$wipe_steps,check-layout"
	local offline="$deactivate,$cleanup"
	local refresh="write,$probe,settle"
	local success="$offline,$refresh,$activate,settle,lookup"
	local forget_function lvm_dir="$temp_dir/lvm"
	# The mock pvs report ends each PV UUID with 100000 plus the device minor.
	local record_prefix="$lvm_dir/pvs_online/0123456789abcdefghijklmnop"
	local disk_record="${record_prefix}100000" other_record="${record_prefix}100017"
	local first_record="${record_prefix}100001" second_record="${record_prefix}100002"
	stub_main_host_operations
	mkdir -p "$lvm_dir"/{pvs_online,pvs_lookup}
	forget_function=$(declare -f forget_target_pv)
	eval "${forget_function//\/run\/lvm/$lvm_dir}"
	# Preserve the full serial stream when the destination is a regular file.
	tee() { command tee -a "$@"; }
	read() {
		kernel_arguments=(image_url=https://images.example/image.qcow2 image_disk=/dev/disk/by-id/test
			update_grub_template=no update_grub_cfg=no create_efi_entry=no)
	}
	image_sha=
	image_auth_token=
	distro_name=
	cloud_init_url=
	file=sha256:abc
	qemu-img() {
		case "$*" in
			'info --output=json ./sha256:abc')
				case "$scenario" in
					oversized) echo '{"format":"qcow2","virtual-size":8192}' ;;
					raw|invalid-raw) echo '{"format":"raw","virtual-size":4096}' ;;
					unsupported) echo '{"format":"vdi","virtual-size":4096}' ;;
					*) echo '{"format":"qcow2","virtual-size":4096}' ;;
				esac
				[[ $scenario != info ]] ;;
			'check -q -f qcow2 ./sha256:abc')
				case "$scenario" in
					corrupt)
						printf 'ERROR cluster %s\n' {1..12} >&2
						return 2 ;;
					leaked) return 3 ;;
				esac ;;
			*) return 1 ;;
		esac
	}
	blkid() { [[ $* == '-p ./sha256:abc' && $scenario == raw ]]; }
	lsblk() {
		case "$*" in
			"-dnro TYPE $test_disk") echo disk ;;
			"-Jblo MAJ:MIN,TYPE,FSTYPE,SIZE,MODEL,SERIAL $test_disk")
				echo '{"blockdevices":[{"maj:min":"8:0","type":"disk","size":17179869184,"model":"Test NVMe","serial":"SER123"}'
				if [[ $scenario == blank ]]; then
					:
				elif grep -qx write "$calls"; then
					echo ',{"maj:min":"8:3","type":"part","fstype":"LVM2_member"}'
				elif [[ $scenario != whole-* ]]; then
					echo ',{"maj:min":"8:1","type":"part","fstype":"LVM2_member"},
						{"maj:min":"8:2","type":"part","fstype":"LVM2_member"},
						{"maj:min":"253:0","type":"lvm","fstype":"ext4"}'
				fi
				echo ']}' ;;
			"-Jlo TYPE,MOUNTPOINTS $test_disk")
				echo '{"blockdevices":[{"type":"disk","mountpoints":[]}'
				case "$scenario" in
					mounted) echo ',{"type":"part","mountpoints":["/mnt/data disk"]}' ;;
					held) echo ',{"type":"lvm","mountpoints":[]}' ;;
				esac
				echo ']}' ;;
			"-Jlo TYPE $test_disk")
				echo check-layout >>"$calls"
				case "$scenario" in
					layout-empty) return 0 ;;
					retained|probe-retained) echo '{"blockdevices":[{"type":"disk"},{"type":"part"}]}' ;;
					*) echo '{"blockdevices":[{"type":"disk"}]}' ;;
				esac
				[[ $scenario != layout-failed ]] ;;
			*) return 1 ;;
		esac
	}
	pvs() {
		local phase=old
		if grep -qx write "$calls"; then phase=new; fi
		[[ $* == *'--reportformat json_std --units b --nosuffix'* && $* == *pv_name* && $* == *pv_uuid* &&
			$* == *pv_size* && $* == *vg_name* && $* == *vg_size* ]] || return 1
		jq -n --arg scenario "$scenario" --arg phase "$phase" '
			def pv($minor; $vg; $count):
				{pv_major:8, pv_minor:$minor, pv_name:"/dev/test\($minor)", vg_name:("vg-" + $vg), vg_uuid:$vg,
				 pv_uuid:"012345-6789-abcd-efgh-ijkl-mnop-\(100000 + $minor)",
				 pv_size:"4294967296", vg_size:($count * 4294967296 | tostring),
				 pv_count:$count, vg_missing_pv_count:0, pv_in_use:1};
			{report:[{pv:[
				(pv(17; "other"; 2) | .vg_name = "vg-local" | .vg_missing_pv_count = 1),
				if $scenario == "blank" then empty
				elif $phase == "new" then
					if $scenario == "new-spanning" then pv(3; "image"; 2), pv(18; "image"; 2)
					else pv(3; "image"; 1) end
				elif $scenario | startswith("whole-") then pv(0; "local"; 1)
				elif $scenario == "spanning" then pv(1; "local"; 1), pv(2; "shared"; 2), pv(18; "shared"; 2)
				elif $scenario == "missing" then (pv(1; "local"; 3), pv(2; "local"; 3)) | .vg_missing_pv_count = 1
				elif $scenario == "unresolved" then pv(1; "local"; 1), pv(2; ""; 0)
				elif $scenario == "unreported" then pv(1; "local"; 1)
				else pv(1; "local"; 2), pv(2; "local"; 2) end
			]}]}
		' || return 1
		[[ $scenario != inventory ]]
	}
	lvs() {
		[[ $1 == --devices && $* == *'--reportformat json_std --units b --nosuffix'* && $* == *lv_active_locally* ]] || return 1
		if grep -qx "$activate" "$calls"; then
			[[ $2 == /dev/test3 ]] || return 1
			echo '{"report":[{"lv":[{"vg_uuid":"image","lv_name":"root","lv_size":"805306368","lv_active_locally":1}]}]}'
		else
			if grep -qx "$deactivate" "$calls"; then return 1; fi
			[[ $2 == /dev/test1,/dev/test2 || $2 == /dev/test0 ]] || return 1
			echo '{"report":[{"lv":[{"vg_uuid":"local","lv_name":"old","lv_size":"3758096384","lv_active_locally":0}]}]}'
		fi
	}
	vgchange() {
		echo "vgchange $*" >>"$calls"
		[[ $scenario != deactivate && ( $1 != -aay || $scenario != activate ) ]]
	}
	pvscan() { echo "pvscan $*" >>"$calls"; return 1; }
	wipefs() { echo "wipefs $*" >>"$calls"; [[ $scenario != wipe ]]; }
	partprobe() { echo "partprobe $*" >>"$calls"; [[ $scenario != probe* ]] || grep -qx write "$calls"; }
	udevadm() {
		echo "$*" >>"$calls"
		if grep -q '^wipefs ' "$calls"; then
			[[ $scenario != final-settle ]]
		else
			[[ $scenario != first-settle ]]
		fi
	}
	write_image_to_disk() { echo write >>"$calls"; }
	get_root_dev() { echo lookup >>"$calls"; root_dev=/dev/test1; }
	expand_root_fs() { :; }
	for row in \
		'info|1|' 'corrupt|1|' 'oversized|1|' 'invalid-raw|1|' 'unsupported|1|' \
		'inventory|1|' 'spanning|1|' 'missing|1|' 'unreported|1|' 'unresolved|1|' \
		"deactivate|1|$deactivate" \
		"first-settle|1|$deactivate,settle" \
		"mounted|1|$deactivate,settle" \
		"held|1|$deactivate,settle" \
		"wipe|1|$deactivate,settle,$wipe" \
		"final-settle|1|$deactivate,$wipe_steps" \
		"retained|1|$deactivate,$cleanup" \
		"probe-retained|1|$deactivate,$cleanup" \
		"layout-failed|1|$deactivate,$cleanup" \
		"layout-empty|1|$deactivate,$cleanup" \
		"record-error|1|$offline" \
		"whole-local|0|$success" \
		"whole-other|0|$success" \
		"new-spanning|1|$offline,$refresh" \
		"activate|1|$offline,$refresh,$activate" \
		"blank|0|$cleanup,$refresh,settle,lookup" \
		"probe|0|$success" \
		"leaked|0|$success" \
		"raw|0|$success" \
		"success|0|$success"; do
		IFS='|' builtin read -r scenario status expected <<<"$row"
		echo '8:1' >"$first_record"
		echo '8:2' >"$second_record"
		case "$scenario" in
			record-error) : >"$first_record" ;;
			whole-local) echo '8:0' >"$disk_record" ;;
			whole-other) echo '8:17' >"$disk_record" ;;
			success)
				echo '8:17' >"$other_record"
				echo 'other' >"$lvm_dir/pvs_lookup/vg-local" ;;
		esac
		: >"$calls"
		: >"$log_output"
		(main) >/dev/null 2>&1
		result=$?
		assert_eq "$scenario cleanup steps" "$expected" "$(paste -sd, "$calls")"
		assert_eq "$scenario main status" "$status" "$result"
		case "$scenario" in
			corrupt)
				assert_eq "limited cluster errors" 3 "$(grep -c '^ERROR cluster' "$log_output")"
				assert_log_contains "9 more diagnostics suppressed"
				assert_log_contains "qemu-img exited 2" ;;
			leaked) assert_log_contains "leaked clusters only, continuing" ;;
			oversized) assert_log_contains "Invalid image size 8192 for disk capacity 4096 bytes" ;;
			unsupported) assert_log_contains "Unsupported image format 'vdi'" ;;
			spanning) assert_log_contains "Volume group vg-shared (UUID shared) is not entirely on $test_disk" ;;
			new-spanning) assert_log_contains "Volume group vg-image (UUID image) is not entirely on $test_disk" ;;
			unreported) assert_log_contains "Missing LVM inventory for 8:2" ;;
			whole-local) [[ ! -e $disk_record ]] || fail "stale whole-disk PV record retained" ;;
			whole-other) [[ -f $disk_record ]] || fail "unrelated PV record removed" ;;
			mounted|held) assert_log_contains "Cannot confirm that $test_disk is free of mounts and holders" ;;
			retained|probe-retained|layout-failed|layout-empty)
				assert_log_contains "Cannot confirm that all partitions and holders have been removed from $test_disk"
				if grep -q "Disk cleanup completed" "$log_output"; then fail "reported cleanup after $scenario"; fi ;;
			record-error)
				assert_log_contains "Failed to clear LVM device record for 8:1"
				if grep -q "Disk cleanup completed" "$log_output"; then fail "reported cleanup after record failure"; fi ;;
			blank)
				assert_log_contains "No existing LVM storage detected on $test_disk"
				assert_log_contains "No new LVM storage detected on $test_disk"
				if grep -q "Clearing stale LVM" "$log_output"; then fail "reported clearing absent records"; fi ;;
			success)
				[[ ! -e $first_record && ! -e $second_record ]] || fail "stale partition PV record retained"
				assert_eq "unrelated PV record" "8:17" "$(<"$other_record")"
				assert_eq "same-name VG lookup" "other" "$(<"$lvm_dir/pvs_lookup/vg-local")"
				assert_log_contains "Image validation passed"
				assert_log_contains "Target disk $test_disk (16 GiB)"
				assert_log_contains "Model   Test NVMe"
				assert_log_contains "Serial  SER123"
				assert_log_contains "PV  /dev/test1  4 GiB"
				assert_log_contains "VG  vg-local  8 GiB"
				assert_log_contains "LV  vg-local/old  3.5 GiB  inactive"
				assert_log_contains "WARNING: Existing data on $test_disk will be lost"
				assert_log_contains "Deactivating volume group vg-local"
				assert_log_contains "Removing existing disk signatures"
				assert_log_contains "Clearing stale LVM device records"
				assert_log_contains "Disk cleanup completed successfully"
				assert_log_contains "Refreshing partition table"
				assert_log_contains "Activating volume group vg-image"
				assert_log_contains "LV  vg-image/root  768 MiB  active"
				if grep -q '/dev/test17' "$log_output"; then fail "unexpected storage diagnostic"; fi ;;
		esac
	done
)
run_disk_cleanup_tests || exit $?

# Exercise main's cloud-init failure branch with all disk operations replaced.
# Keep the real cloud-init downloader and its curl/tee status handling.
echo "required cloud-init failures stop provisioning; optional network-config failures are skipped"
run_cloud_init_failure_tests() (
	local cloud_init_function
	cloud_init_function=$(declare -f add_cloud_init)
	eval "${cloud_init_function//\/mnt/$temp_dir/cloud-root}"
	stub_main_host_operations
	read() {
		kernel_arguments=(image_url=https://images.example/image.qcow2 image_disk=/dev/test
			'ds=nocloud-net;s=https://cloud.example/seed' update_grub_template=no update_grub_cfg=no insecure_tls=yes)
	}
	expand_root_fs() { :; }
	curl() {
		local request output_path
		printf '%s\n' "$@" >>"$temp_dir/cloud-curl-args"
		while [ "$#" -gt 0 ]; do
			case "$1" in
				--output) shift; output_path=$1 ;;
				https://cloud.example/seed/*) request=$1 ;;
			esac
			shift
		done
		printf '%s\n' "${request##*/}" >>"$temp_dir/cloud-downloads"
		if [[ "${request##*/}" == "$failed_file" ]]; then
			if [[ "$file_state" == partial ]]; then
				printf 'partial download\n' >"$output_path"
			fi
			return "$download_failure"
		fi
		printf 'downloaded %s\n' "${request##*/}" >"$output_path"
	}
	local scenario failed_file download_failure expected_result file_state
	local expected_count result main_output network_seed
	network_seed="$temp_dir/cloud-root/var/lib/cloud/seed/nocloud-net/network-config"
	mkdir -p "${network_seed%/*}"
	for scenario in \
		'user-data|60|1|required' \
		'meta-data|60|1|required' \
		'network-config|60|0|stale' \
		'network-config|22|0|partial' \
		'none|0|0|present' \
		'network-config|60|1|cleanup'; do
		IFS='|' builtin read -r failed_file download_failure expected_result file_state <<<"$scenario"
		case "$failed_file" in user-data) expected_count=1 ;; meta-data) expected_count=2 ;; *) expected_count=3 ;; esac
		if [[ "$file_state" == cleanup ]]; then
			rm -f "$network_seed"
			mkdir "$network_seed"
		else
			printf 'stale network configuration\n' >"$network_seed"
		fi
		image_sha=
		image_auth_token=
		distro_name=
		curl_args=()
		: >"$temp_dir/cloud-downloads"
		: >"$temp_dir/cloud-curl-args"
		: >"$temp_dir/unmounts"
		rm -f "$temp_dir/provisioning-continued"
		main_output=$(main 2>&1)
		result=$?
		assert_eq "$failed_file download attempts" "$expected_count" "$(wc -l <"$temp_dir/cloud-downloads" | tr -d ' ')"
		assert_eq "$failed_file kernel TLS override" "$expected_count" "$(grep -cx -- -k "$temp_dir/cloud-curl-args")"
		assert_eq "$failed_file unmount" /mnt "$(cat "$temp_dir/unmounts")"
		assert_eq "$scenario main status" "$expected_result" "$result"
		if [[ "$expected_result" == 0 ]]; then
			[[ -f "$temp_dir/provisioning-continued" ]] || fail "successful provisioning stopped"
			if [[ "$failed_file" == network-config ]]; then
				[[ ! -e "$network_seed" ]] || fail "failed optional download left a seed file"
				[[ "$main_output" == *"Skipping optional cloud-init network-config"* ]] ||
					fail "main did not report the skipped optional file"
			else
				assert_eq "successful network-config contents" 'downloaded network-config' "$(cat "$network_seed")"
			fi
		else
			[[ ! -f "$temp_dir/provisioning-continued" ]] || fail "provisioning continued after $failed_file failed"
			if [[ "$file_state" == cleanup ]]; then
				[[ -d "$network_seed" ]] || fail "cleanup failure fixture disappeared"
				[[ "$main_output" == *"Failed to remove incomplete cloud-init network-config"* ]] ||
					fail "main did not report the cleanup failure"
			else
				[[ "$main_output" == *"Failed to download cloud-init $failed_file"* ]] ||
					fail "main did not report the failed cloud-init file"
			fi
		fi
	done
)
run_cloud_init_failure_tests || exit $?

echo "partition identifier types"
set_blkid_result 0 "/dev/targetp16" ""
devices=()
find_devices_by_identifier PARTUUID boot devices >/dev/null 2>&1 ||
	fail "PARTUUID lookup was rejected"
assert_eq "PARTUUID lookup device" "/dev/targetp16" "${devices[0]}"
if find_devices_by_identifier DEVNAME boot devices >/dev/null 2>&1; then
	fail "unsupported identifier type was accepted"
fi
assert_log_contains "Unsupported block device identifier type: DEVNAME"

echo "partition table failures stop imaging before partition discovery"
run_partition_table_tests() (
	local row scenario sgdisk_status partprobe_status expected_status expected_calls diagnostic result
	local calls="$temp_dir/partition-table-calls"
	local gpt="write,sgdisk -epv $test_disk"
	local refresh="$gpt,partprobe $test_disk"
	local gpt_error="Failed to update GPT on $test_disk"
	local refresh_error="Failed to refresh partition table on $test_disk"
	stub_main_host_operations
	release_existing_disk_state() { :; }
	read() {
		kernel_arguments=(image_url=https://images.example/image.qcow2 image_disk=/dev/disk/by-id/test
			update_grub_template=no update_grub_cfg=no create_efi_entry=no)
	}
	flock() { [[ $scenario != lock-error ]] && command flock "$@"; }
	write_image_to_disk() {
		if command flock -xn "$test_disk" true; then echo unlocked >>"$calls"; fi
		echo write >>"$calls"
		[[ $scenario != write-error ]]
	}
	sgdisk() {
		if command flock -xn "$test_disk" true; then echo unlocked >>"$calls"; fi
		echo "sgdisk $*" >>"$calls"
		return "$sgdisk_status"
	}
	partprobe() {
		command flock -xn "$test_disk" true || echo locked >>"$calls"
		echo "partprobe $*" >>"$calls"
		return "$partprobe_status"
	}
	activate_image_volume_groups() { echo activate >>"$calls"; }
	get_root_dev() { echo lookup >>"$calls"; root_dev=/dev/test1; }
	mount() { echo "mount $*" >>"$calls"; }
	systemctl() { echo "systemctl $*" >>"$calls"; }
	expand_root_fs() { :; }
	image_sha=
	image_auth_token=
	distro_name=
	cloud_init_url=
	for row in \
		"lock-error|0|0|1||Failed to lock $test_disk for imaging" \
		"write-error|0|0|1|write|" \
		"gpt-read-error|2|0|1|$gpt|$gpt_error (sgdisk exited 2)" \
		"gpt-write-error|4|0|1|$gpt|$gpt_error (sgdisk exited 4)" \
		"refresh-error|0|1|1|$refresh|$refresh_error (partprobe exited 1)" \
		"mbr-refresh-error|3|1|1|$refresh|$refresh_error (partprobe exited 1)" \
		"mbr|3|0|0|$refresh,activate,lookup,mount /dev/test1 /mnt|"; do
		IFS='|' builtin read -r scenario sgdisk_status partprobe_status expected_status expected_calls diagnostic <<<"$row"
		: >"$log_output"
		: >"$calls"
		(main) >/dev/null 2>&1
		result=$?
		assert_eq "$scenario main status" "$expected_status" "$result"
		assert_eq "$scenario provisioning steps" "$expected_calls" "$(paste -sd, "$calls")"
		if [[ -n "$diagnostic" ]]; then
			assert_log_contains "$diagnostic"
		fi
	done
)
run_partition_table_tests || exit $?

echo "root filesystem mount and unmount failures stop imaging"
run_root_mount_tests() (
	local row scenario mount_status umount_status expected_status expected_calls diagnostic result
	local calls="$temp_dir/root-mount-calls"
	local mount_call="mount /dev/test1 /mnt"
	local through_umount="$mount_call,grub-template,test-user,umount /mnt"
	stub_main_host_operations
	read() {
		kernel_arguments=(image_url=https://images.example/image.qcow2 image_disk=/dev/test
			update_grub_template=yes update_grub_cfg=no)
	}
	mount() { echo "mount $*" >>"$calls"; return "$mount_status"; }
	modify_grub_template() { echo grub-template >>"$calls"; [[ "$scenario" != template-failure ]]; }
	add_testing_user() { echo test-user >>"$calls"; }
	umount() { echo "umount $*" >>"$calls"; return "$umount_status"; }
	expand_root_fs() { echo expand >>"$calls"; [[ "$scenario" != expansion-failure ]]; }
	configure_efi_boot() { echo firmware >>"$calls"; }
	image_sha=
	image_auth_token=
	distro_name=
	cloud_init_url=
	for row in \
		"mount failure|32|0|1|$mount_call|Failed to mount root filesystem /dev/test1 on /mnt (mount exited 32)" \
		"unmount failure|0|32|1|$through_umount|Failed to unmount root filesystem /dev/test1 from /mnt (umount exited 32)" \
		"template-failure|0|0|1|$mount_call,grub-template,umount /mnt|" \
		"expansion-failure|0|0|1|$through_umount,expand|" \
		"success|0|0|0|$through_umount,expand,firmware|"; do
		IFS='|' builtin read -r scenario mount_status umount_status expected_status expected_calls diagnostic <<<"$row"
		: >"$log_output"
		: >"$calls"
		(main) >/dev/null 2>&1
		result=$?
		assert_eq "root $scenario main status" "$expected_status" "$result"
		assert_eq "root $scenario provisioning steps" "$expected_calls" "$(paste -sd, "$calls")"
		if [[ -n "$diagnostic" ]]; then
			assert_log_contains "$diagnostic"
		fi
	done
)
run_root_mount_tests || exit $?

# Use a fresh main subshell per command line. Only intercept the kernel read,
# since EFI discovery and BootOrder parsing use the read builtin too.
stub_profile_operations() {
	stub_main_host_operations
	image_sha= image_auth_token= distro_name=
	# Preserve earlier serial messages when cleanup also logs through tee.
	tee() { command tee -a "$@"; }
	read() {
		if [[ "$*" == '-r -a kernel_arguments' ]]; then
			kernel_arguments=("${boot_args[@]}")
		else
			builtin read "$@"
		fi
	}
	record() { printf '%s\n' "$*" >>"$calls"; }
	precheck_image_identifiers() { record "check-${rootfs_label:-none}"; }
	validate_image() { record validate; }
	release_existing_disk_state() { record clean; }
	write_image_and_update_gpt() { record write; }
	partprobe() { record probe; }
	udevadm() { record "$1"; }
	activate_image_volume_groups() { record activate; }
	get_root_dev() { record root; root_dev=/dev/test1; }
	mount() { record "mount $*"; }
	umount() { record "umount $*"; }
	modify_grub_template() { record template; }
	add_cloud_init() { record seed; }
	add_testing_user() { if [[ -n "$forge_test_user" ]]; then record user; fi; }
	expand_root_fs() { record expand; }
}

check_profile() {
	local description=$1 expected_status=$2 expected_calls=$3 result
	shift 3
	local -a boot_args=(image_url=https://images.example/image.qcow2 image_disk=/dev/test "$@")
	: >"$calls"
	: >"$log_output"
	(main) >"$temp_dir/profile-output" 2>&1
	result=$?
	if [[ "$result" != "$expected_status" ]]; then
		cat "$temp_dir/profile-output" >&2
		fail "$description: expected status $expected_status, got $result"
	fi
	assert_eq "$description operations" "$expected_calls" "$(paste -sd, "$calls")"
}

echo "imaging options: guest edits and expansion require a root mount, EFI does not"
run_imaging_option_tests() (
	local calls="$temp_dir/profile-calls" arg
	local with_root=check-cloudimg-rootfs,validate,clean,write,probe,activate
	local mounted='root,mount /dev/test1 /mnt'
	local -a quiet=(expand_rootfs=no create_efi_entry=no)
	stub_profile_operations
	modify_grub_cfg() { record grub; }
	get_efi_dev() { record esp; }
	configure_efi_boot() { record firmware; }
	# run_efi_registration_tests covers the profile with no root access.
	check_profile defaults 0 "$with_root,esp,$mounted,template,grub,umount /mnt,expand,settle,firmware"
	check_profile "expansion alone mounts root" 0 "$with_root,$mounted,umount /mnt,expand" \
		update_grub_template=no update_grub_cfg=no create_efi_entry=no
	check_profile "expansion settles before EFI registration" 0 "$with_root,esp,$mounted,umount /mnt,expand,settle,firmware" \
		update_grub_template=no update_grub_cfg=no
	check_profile "GRUB template needs root, not the ESP" 0 "$with_root,$mounted,template,umount /mnt" \
		update_grub_cfg=no "${quiet[@]}"
	check_profile "GRUB menu resolves the ESP without registering it" 0 "$with_root,esp,$mounted,grub,umount /mnt" \
		update_grub_template=no "${quiet[@]}"
	check_profile "NoCloud seed alone mounts root" 0 "$with_root,$mounted,seed,umount /mnt" \
		update_grub_template=no update_grub_cfg=no "${quiet[@]}" 'ds=nocloud-net;s=https://cloud.example/seed/'
	check_profile "test user alone mounts root" 0 "$with_root,$mounted,user,umount /mnt" \
		update_grub_template=no update_grub_cfg=no "${quiet[@]}" create_forge_test_user=tester:password

	(
		function [() {
			if [[ "$1" == '!' && "${2-}" == -b ]]; then [[ "$3" == /dev/test1 ]]; return; fi
			builtin [ "$@"
		}
		check_profile "root is not a block device" 1 "$with_root,esp,root"
		assert_log_contains "Root device /dev/test1 is not a block device"
	) || exit $?
	(
		# Only the settle after expansion fails. The image is already written.
		expand_root_fs() { record expand; udevadm() { record "$1"; return 1; }; }
		check_profile "slow udev after expansion does not fail imaging" 0 \
			"$with_root,esp,$mounted,umount /mnt,expand,settle,firmware" update_grub_template=no update_grub_cfg=no
		assert_log_contains "WARNING: udevadm settle failed after expanding /dev/test1"
	) || exit $?

	for arg in expand_rootfs=invalid create_efi_entry=; do
		check_profile "$arg" 1 '' "$arg"
		assert_log_contains "expand_rootfs and create_efi_entry must be yes or no"
	done
)
run_imaging_option_tests || exit $?

echo "EFI registration without root access and boot ordering after guest ESP fallback"
run_efi_registration_tests() (
	local calls="$temp_dir/efi-calls" test_disk="$temp_dir/nvme0n1" scenario=normal
	local -a flags=(update_grub_template=no update_grub_cfg=no expand_rootfs=no)
	local prepared=check-none,validate,clean,write,probe
	local ready="$prepared,settle" esp_tree="$temp_dir/efi-tree"
	local loader='\EFI\rocky\shimx64.efi'
	local create="--create --disk $test_disk --part 2 --label rocky --loader $loader"
	local registered="mount-esp,-B -L rocky,$create,-o 0003,0007,0002,detach-esp"
	local TMPDIR="$temp_dir/efi-tmp"
	export TMPDIR
	mkdir -p "$TMPDIR" "$esp_tree/rocky" || fail "create mock ESP"
	touch "$esp_tree/rocky/shimx64.efi"
	stub_profile_operations
	uname() { if [[ "$scenario" == arm ]]; then echo aarch64; else echo x86_64; fi; }
	lsblk() {
		case "$*" in
			"-dnro TYPE $test_disk") echo disk ;;
			"-dnro TYPE ${test_disk}p2") echo part ;;
			"-dnro MAJ:MIN $test_disk") echo 259:0 ;;
			"-snro MAJ:MIN,TYPE ${test_disk}p2")
				echo '259:2 part'
				if [[ "$scenario" == other-disk ]]; then echo '259:9 disk'; else echo '259:0 disk'; fi ;;
			*) return 1 ;;
		esac
	}
	sgdisk() {
		record gpt
		[[ "$*" == "-p $test_disk" ]] || return 1
		case "$scenario" in
			no-esp*) return 0 ;;
			read-error) return 2 ;;
		esac
		echo '2  2048  526335  256.0 MiB  EF00  EFI System Partition'
		[[ "$scenario" != two-esps ]] || echo '4  526336  1050623  256.0 MiB  EF00  Second ESP'
	}
	blkid() {
		record "$4"
		[[ "$4" == UUID=EFI-ID || "$4" == LABEL=UEFI ]] || return 2
		echo "${test_disk}p2"
	}
	# Model a read-only ESP attachment by moving a fixture into the private
	# mountpoint. A failed mount can leave the attachment in place.
	mount() {
		record mount-esp
		[[ "$#" == 6 && "$1 $2 $3 $4 $5" == "-t vfat -o ro,nosuid,nodev,noexec ${test_disk}p2" &&
		   "$6" == "$TMPDIR"/* && -d "$6" ]] || return 1
		[[ "$scenario" != mount-error ]] || return 32
		mv "$esp_tree" "$6/EFI" || return 1
		[[ "$scenario" != partial-mount ]]
	}
	mountpoint() { [[ -d "${!#}/EFI" ]]; }
	umount() {
		record detach-esp
		[[ "$1" == "$TMPDIR"/* ]] || return 1
		mv "$1/EFI" "$esp_tree" || return 1
		[[ "$scenario" != detach-error ]]
	}
	efibootmgr() {
		case "$1" in
			-B) record "$*"; return 1 ;; # No stale entries on a fresh install.
			--create) record "$*"; [[ "$scenario" != create-error ]] ;;
			-v)
				[[ "$scenario" != list-error ]] || return 1
				# Only a newly registered OS should move ahead of the shell.
				printf 'BootOrder: 0002,0007,0003\nBoot0007* rocky\tHD(2,GPT,...)\n'
				printf 'Boot0002* Shell\tVenHw(...)\nBoot0003* PXEv4\tMAC(...)\n' ;;
			-o) record "$*"; [[ "$scenario" != *order-error ]] ;;
			*) record unexpected; return 1 ;;
		esac
	}

	check_profile "EFI boot without root discovery" 0 "$ready,gpt,$registered" "${flags[@]}"
	check_profile "no firmware changes" 0 "$ready" "${flags[@]}" create_efi_entry=no
	check_profile "explicit ESP" 0 "$ready,UUID=EFI-ID,$registered" "${flags[@]}" efifs_uuid=EFI-ID
	efi_label=UEFI
	check_profile "distro ESP label" 0 "$ready,LABEL=UEFI,$registered" "${flags[@]}"
	efi_label=absent
	check_profile "missing ESP label falls back to GPT" 0 "$ready,LABEL=absent,gpt,$registered" "${flags[@]}"
	efi_label=
	check_profile "unknown ESP never falls back" 1 "$ready,UUID=missing" "${flags[@]}" efifs_uuid=missing
	scenario=no-esp
	check_profile "$scenario" 0 "$ready,gpt" "${flags[@]}"
	assert_log_contains "EFI device not resolved"
	(
		# The guest can mount its ESP through fstab even when the imager
		# cannot identify a partition to use for a new firmware entry.
		local guest="$temp_dir/efi-guest" functions
		mkdir -p "$guest/boot/grub" "$guest/etc" || fail "create EFI guest"
		cd "$guest" || fail "enter EFI guest"
		echo 'LABEL=EFI /boot/efi vfat defaults 0 1' >etc/fstab
		functions=$(declare -f modify_grub_cfg select_update_grub_boot guest_realpath guest_boot_target mount_efi)
		eval "${functions//\/mnt/.}"
		mount() { :; }
		umount() { [[ "$1" != ./boot/efi ]] || record detach-esp; }
		chroot() {
			case "$4" in
				'command -v update-grub') return 0 ;;
				'mount /boot/efi'|update-grub) record "$4" ;;
				*) return 1 ;;
			esac
		}
		check_profile "guest ESP mount preserves network-first boot" 0 \
			"check-cloudimg-rootfs,validate,clean,write,probe,activate,gpt,root,mount /boot/efi,update-grub,detach-esp,-o 0003,0002,0007" \
			update_grub_template=no expand_rootfs=no
		scenario=no-esp-order-error
		check_profile "guest ESP reorder failure stops imaging" 1 \
			"check-cloudimg-rootfs,validate,clean,write,probe,activate,gpt,root,mount /boot/efi,update-grub,detach-esp,-o 0003,0002,0007" \
			update_grub_template=no expand_rootfs=no
	) || exit $?
	(
		# Hide the tool without falling through to a real efibootmgr on PATH.
		scenario=normal
		command() {
			[[ "$*" != '-v efibootmgr' ]] || return 1
			builtin command "$@"
		}
		check_profile "missing efibootmgr" 0 "$ready,gpt" "${flags[@]}"
		assert_log_contains "efibootmgr not available"
	) || exit $?
	scenario=two-esps
	check_profile "$scenario" 0 "$ready,gpt,$registered" "${flags[@]}"
	assert_log_contains "Multiple EFI system partitions on $test_disk (2, 4); using partition 2"
	for scenario in other-disk read-error; do
		check_profile "$scenario" 1 "$ready,gpt" "${flags[@]}"
	done
	scenario=mount-error
	check_profile "$scenario" 1 "$ready,gpt,mount-esp" "${flags[@]}"
	scenario=partial-mount
	check_profile "$scenario" 1 "$ready,gpt,mount-esp,detach-esp" "${flags[@]}"
	for scenario in create-error list-error; do
		check_profile "$scenario" 1 "$ready,gpt,mount-esp,-B -L rocky,$create,detach-esp" "${flags[@]}"
	done
	scenario=order-error
	check_profile "$scenario" 1 "$ready,gpt,$registered" "${flags[@]}"
	scenario=arm
	mv "$esp_tree/rocky/shimx64.efi" "$esp_tree/rocky/shimaa64.efi" || fail "stage ARM shim"
	check_profile "$scenario" 0 "$ready,gpt,${registered/shimx64/shimaa64}" "${flags[@]}"
	scenario=no-shim
	check_profile "$scenario" 0 "$ready,gpt,mount-esp,-o 0003,0002,0007,detach-esp" "${flags[@]}"
	assert_log_contains "No shimx64.efi found"
	[[ -z $(ls -A "$TMPDIR") ]] || fail "temporary EFI mountpoint leaked"
	mv "$esp_tree/rocky/shimaa64.efi" "$esp_tree/rocky/shimx64.efi" || fail "restore x86 shim"
	scenario=detach-error
	check_profile "$scenario" 1 "$ready,gpt,$registered" "${flags[@]}"

	udevadm() { record "$1"; return 1; }
	check_profile "settle error" 1 "$ready" "${flags[@]}"
	write_image_and_update_gpt() { record write; return 1; }
	check_profile "write error" 1 "${prepared%,probe}" "${flags[@]}"
)
run_efi_registration_tests || exit $?

echo "GRUB2 generation releases the ESP without changing firmware"
run_grub2_cleanup_tests() (
	local actions="$temp_dir/grub2-actions" root="$temp_dir/grub2-root"
	local generator_status detach_status expected_status row
	local grub_function
	mkdir -p "$root/usr/sbin" "$root/boot/grub2"
	cd "$root" || fail "enter GRUB2 fixture"
	touch usr/sbin/grub2-mkconfig boot/grub2/grub.cfg
	grub_function=$(declare -f modify_grub_cfg)
	eval "${grub_function//\/mnt/.}"
	resolve_boot_partition() { boot_part=; }
	mount() { :; }
	mount_efi() { echo esp >>"$actions"; }
	umount() {
		if [[ "$1" == "$efi_mountpoint" ]]; then
			echo detach >>"$actions"
			return "$detach_status"
		fi
	}
	chroot() {
		case "$4" in
			'grub2-mkconfig --help') return 0 ;;
			'grub2-mkconfig '*'/boot/grub2/grub.cfg') echo generate >>"$actions"; return "$generator_status" ;;
			*) return 1 ;;
		esac
	}
	configure_efi_boot() { fail "GRUB2 attempted firmware configuration"; }
	create_efi_boot_entry() { fail "GRUB2 attempted EFI registration"; }
	set_boot_order() { fail "GRUB2 attempted to change BootOrder"; }
	for row in 0:0:0 23:0:23 0:32:32; do
		IFS=: builtin read -r generator_status detach_status expected_status <<<"$row"
		: >"$actions"
		modify_grub_cfg >/dev/null 2>&1
		assert_eq "GRUB2 status ($row)" "$expected_status" "$?"
		assert_eq "GRUB2 actions" $'esp\ngenerate\ndetach' "$(<"$actions")"
	done
	# Without a menu, release the ESP and leave BootOrder alone.
	rm boot/grub2/grub.cfg
	for row in 0:0 32:32; do
		IFS=: builtin read -r detach_status expected_status <<<"$row"
		grub_updated=no
		: >"$actions"
		modify_grub_cfg >/dev/null 2>&1
		assert_eq "missing menu status ($row)" "$expected_status" "$?"
		assert_eq "missing menu actions" $'esp\ndetach' "$(<"$actions")"
		assert_eq "missing menu leaves BootOrder alone" no "$grub_updated"
	done
)
run_grub2_cleanup_tests || exit $?

fstab="$temp_dir/fstab"
stderr_file="$temp_dir/stderr"
image_disk=/dev/target
bootfs_uuid=

assert_stderr_contains() {
	local expected=$1

	if ! grep -Fq -- "$expected" "$stderr_file"; then
		fail "stderr does not contain [$expected]"
	fi
}

echo "partition naming"
assert_eq "nvme partition name" "/dev/nvme0n1p16" "$(partition_on_disk /dev/nvme0n1 16)"
assert_eq "sd partition name" "/dev/sda2" "$(partition_on_disk /dev/sda 2)"

echo "fstab: dedicated /boot partition"
printf '%s\n' \
	'# /etc/fstab: static file system information.' \
	'' \
	'LABEL=cloudimg-rootfs	/	ext4	discard,commit=30,errors=remount-ro	0 1' \
	'LABEL=UEFI	/boot/efi	vfat	umask=0077	0 1' \
	'#LABEL=OLDBOOT	/boot	ext4	defaults	0 2' \
	'   LABEL=BOOT	/boot/	ext4	defaults,x-systemd.device-timeout=30	0 2  ' \
	'none	/tmp	tmpfs	defaults	0 0' >"$fstab"
set_blkid_result 0 "/dev/targetp16" ""
resolved=$(resolve_fstab_mount_device /boot /dev/target "$fstab") ||
	fail "fstab /boot entry was not resolved"
assert_eq "fstab /boot device" "/dev/targetp16" "$resolved"
resolve_boot_partition "$fstab" >/dev/null ||
	fail "resolve_boot_partition failed on a split /boot image"
assert_eq "split /boot partition" "/dev/targetp16" "$boot_part"
assert_eq "split /boot source" "fstab" "$boot_part_source"
assert_log_contains "Resolved /boot from $fstab to /dev/targetp16"

echo "fstab: PARTLABEL source with an escaped space"
printf '%s\n' 'PARTLABEL=boot\040fs	/boot	ext4	defaults	0 2' >"$fstab"
set_blkid_result 0 "/dev/targetp16" ""
resolved=$(resolve_fstab_mount_device /boot /dev/target "$fstab") ||
	fail "PARTLABEL /boot entry was not resolved"
assert_eq "PARTLABEL /boot device" "/dev/targetp16" "$resolved"
grep -Fxq -- 'PARTLABEL=boot fs' "$temp_dir/blkid-args" || fail "escaped PARTLABEL changed"

echo "fstab: Ubuntu /boot UUID device path"
boot_uuid=12345678-1234-5678-9abc-123456789abc
printf '%s\n' "/dev/disk/by-uuid/$boot_uuid /boot ext4 defaults 0 2" >"$fstab"
set_blkid_result 0 "/dev/targetp16" ""
resolve_boot_partition "$fstab" >/dev/null ||
	fail "UUID device-path /boot entry was not resolved"
assert_eq "UUID device-path partition" "/dev/targetp16" "$boot_part"
assert_eq "UUID device-path source" "fstab" "$boot_part_source"
grep -Fxq -- "UUID=$boot_uuid" "$temp_dir/blkid-args" ||
	fail "UUID device path was not resolved by its filesystem identifier"
set_blkid_result 0 "/dev/otherp1" ""
if resolve_boot_partition "$fstab" >/dev/null 2>&1; then
	fail "UUID device path on another disk was accepted"
fi
assert_log_contains \
	"Device /dev/otherp1 with UUID=$boot_uuid is not exclusively backed by image disk /dev/target"

echo "fstab: /boot on another disk"
printf '%s\n' 'LABEL=BOOT	/boot	ext4	defaults	0 2' >"$fstab"
set_blkid_result 0 "/dev/otherp1" ""
if resolve_boot_partition "$fstab" >/dev/null 2>&1; then
	fail "off-target /boot was accepted"
fi
assert_log_contains \
	"Device /dev/otherp1 with LABEL=BOOT is not exclusively backed by image disk /dev/target"

echo "fstab: /boot inside the root filesystem"
printf '%s\n' 'LABEL=cloudimg-rootfs	/	ext4	defaults	0 1' >"$fstab"
set_blkid_result 2 "" ""
resolve_boot_partition "$fstab" >/dev/null ||
	fail "resolve_boot_partition failed on a merged /boot image"
assert_eq "merged /boot partition" "" "$boot_part"
assert_eq "merged /boot source" "" "$boot_part_source"
assert_log_contains "$fstab has no /boot entry"


echo "fstab: device path source"
printf '%s\n' '/dev/sda2	/boot	ext4	defaults	0 2' >"$fstab"
set_blkid_result 2 "" ""
if resolve_boot_partition "$fstab" >/dev/null 2>"$stderr_file"; then
	fail "device-path /boot source was accepted"
fi
assert_eq "device-path partition" "" "$boot_part"
assert_eq "device-path source" "" "$boot_part_source"
assert_stderr_contains "names /boot by [/dev/sda2], which cannot be resolved on /dev/target"

echo "fstab: unsupported source"
printf '%s\n' 'none	/boot	tmpfs	defaults	0 0' >"$fstab"
set_blkid_result 2 "" ""
if resolve_boot_partition "$fstab" >/dev/null 2>"$stderr_file"; then
	fail "unsupported /boot source was accepted"
fi
assert_eq "unsupported-source partition" "" "$boot_part"
assert_stderr_contains "names /boot by [none], which cannot be resolved on /dev/target"

echo "fstab: missing"
rm -f "$fstab"
root_dev=/dev/target3
set_blkid_result 2 "" ""
resolve_boot_partition "$fstab" >/dev/null ||
	fail "resolve_boot_partition failed without an fstab"
assert_eq "missing-fstab fallback" "/dev/target1" "$boot_part"
assert_eq "missing-fstab source" "default" "$boot_part_source"
assert_log_contains "No $fstab in the image; defaulting /boot to /dev/target1"

echo "fstab: missing and partition 1 is root"
root_dev=/dev/target1
set_blkid_result 2 "" ""
resolve_boot_partition "$fstab" >/dev/null ||
	fail "resolve_boot_partition failed without an fstab when partition 1 is root"
assert_eq "root-on-p1 partition" "" "$boot_part"
assert_eq "root-on-p1 source" "" "$boot_part_source"
assert_log_contains "/dev/target1 is the root filesystem; /boot stays on it"
root_dev=

echo "bootfs_uuid overrides fstab"
printf '%s\n' 'LABEL=BOOT	/boot	ext4	defaults	0 2' >"$fstab"
bootfs_uuid=boot-override
set_blkid_result 0 "/dev/targetp2" ""
resolve_boot_partition "$fstab" >/dev/null ||
	fail "bootfs_uuid override failed"
assert_eq "override partition" "/dev/targetp2" "$boot_part"
assert_eq "override source" "override" "$boot_part_source"
assert_log_contains "Resolved /boot from bootfs_uuid=boot-override to /dev/targetp2"
bootfs_uuid=

echo "update-grub: mount the selected boot filesystem over a stale root directory"
(
	root="$temp_dir/update-grub-root"
	boot="$temp_dir/selected-boot"
	covered="$temp_dir/covered-boot"
	actions="$temp_dir/grub-actions"
	boot_mount_status=0
	injected_umount_status=0
	esp_status=0
	mkdir -p "$root/boot/grub" "$root/etc" "$boot/grub"
	cd "$root" || fail "enter fixture root"
	root=$(pwd -P)
	echo stale >boot/grub/grub.cfg
	ln -s guest-fstab etc/fstab
	functions=$(declare -f modify_grub_cfg select_update_grub_boot guest_realpath guest_boot_target mount_boot_for_update_grub check_update_grub_menu_mount)
	eval "${functions//\/mnt/.}"
	(
		guest_fstab=./etc/fstab efifs_uuid= efi_dev=
		chroot() { echo "$*" >>"$actions"; }
		: >"$actions"
		ln -s grub boot/efi
		if mount_efi >/dev/null 2>"$stderr_file"; then fail "mounted EFI over the GRUB menu"; fi
		assert_stderr_contains 'would cover the GRUB menu'
		[[ ! -s "$actions" ]] || fail "mounted an ESP that would hide the menu"
		ln -sfn grub/esp boot/efi
		mount_efi >/dev/null || fail "rejected an ESP that leaves the menu visible"
		assert_eq "resolved ESP used for GRUB and cleanup" '/mnt/boot/grub/esp' "$efi_mountpoint"
		assert_eq "mount a nested ESP" '/mnt /bin/sh -c mount /boot/efi' "$(<"$actions")"
		# The mount command can fail after attaching another layer at
		# the same path. Only the new layer belongs to this attempt.
		mkdir -p boot/grub/esp
		esp_function=$(declare -f mount_efi)
		eval "${esp_function//\/mnt/.}"
		findmnt() { cat esp-id; }
		mountpoint() { return 0; }
		chroot() {
			[[ "$attachment" != new ]] || echo 101 >esp-id
			return 9
		}
		umount() { echo "$1" >>"$actions"; }
		for attachment in old new; do
			echo 100 >esp-id
			: >"$actions"
			mount_efi >/dev/null
			assert_eq "ESP mount error with $attachment attachment" 9 "$?"
			expected=
			[[ "$attachment" != new ]] || expected=./boot/grub/esp
			assert_eq "ESP released with $attachment attachment" "$expected" "$(<"$actions")"
		done
		rm boot/efi
	) || exit $?
	mountpoint() {
		[[ "${!#}" == ./boot ]] || return 1
		[[ -d "$covered" ]] || return 32
		return "${post_mountpoint_status:-0}"
	}
	mount() { :; }
	umount() {
		if [[ "$1" == "$efi_mountpoint" ]]; then
			echo detach-esp >>"$actions"
			return "${injected_esp_umount_status:-0}"
		fi
	}
	mount_efi() { echo esp >>"$actions"; return "$esp_status"; }
	configure_efi_boot() { fail "GRUB attempted firmware configuration"; }
	create_efi_boot_entry() { fail "GRUB attempted EFI registration"; }
	set_boot_order() { fail "GRUB attempted to change BootOrder"; }
	chroot() {
		[[ "$1" == . ]] || return 1
		shift
		case "$1" in
			test) [[ "$2" == -d && -d ".$3" ]] ;;
			mkdir) [[ "$*" == 'mkdir -p /boot' ]] && mkdir -p boot ;;
			mount)
				echo "$*" >>"$actions"
				[[ "$boot_mount_status" != nofail ]] || return 0
				[[ "$boot_mount_status" == 0 || "$boot_mount_status" == partial ]] || return "$boot_mount_status"
				# Model mounting a second filesystem over the stale root directory.
				mv boot "$covered" && mv "$boot" boot || return 1
				[[ "$boot_mount_status" != partial ]] ;;
			findmnt)
				[[ "$*" == 'findmnt --kernel --mountpoint /boot --source /dev/targetp16 --noheadings' && -d "$covered" ]] ;;
			umount)
				echo "$*" >>"$actions"
				[[ -d "$covered" ]] || return 32
				[[ "$2" == /boot && "$injected_umount_status" == 0 ]] || return 32
				mv boot "$boot" && mv "$covered" boot ;;
			/bin/sh)
				[[ "$3" != 'command -v update-grub' ]] || return 0
				[[ "$3" == update-grub ]] || return 1
				echo update-grub >>"$actions"
				[[ "${generator_status:-0}" == 0 ]] || return "$generator_status"
				echo generated >boot/grub/grub.cfg ;;
			*) return 1 ;;
		esac
	}
	(
		select_update_grub_boot() { fail "guest without update-grub reached Ubuntu boot selection"; }
		mount_efi() { return 1; }
		chroot() { echo "$*" >>"$actions"; return 1; }
		mkdir -p usr/sbin
		touch usr/sbin/grub2-mkconfig
		: >"$actions"
		modify_grub_cfg >/dev/null 2>&1
		[[ ! -s "$actions" ]] || fail "GRUB2 guest reached Ubuntu generator discovery"
		rm usr/sbin/grub2-mkconfig
		modify_grub_cfg >/dev/null 2>&1
		assert_eq "guest without update-grub" '. /bin/sh -c command -v update-grub' "$(<"$actions")"
	) || exit $?

	# A scoped tag lookup must receive the exact token and override device.
	blkid() {
		case "$*" in
			'-c /dev/null -t LABEL=BOOT -o device'|'-c /dev/null -t UUID=separate-boot -o device'|\
			'-c /dev/null -t UUID=separate-boot -o device /dev/targetp16')
				[[ "$mock_blkid_status" == 0 ]] || return "$mock_blkid_status"
				echo /dev/targetp16 ;;
			'-c /dev/null -t LABEL=OTHER -o device /dev/targetp16') return 2 ;;
			'-c /dev/null -t LABEL=OTHER -o device') echo /dev/targetp2 ;;
			*) return 4 ;;
		esac
	}
	ln -s /boot boot-alias
	ln -s efi boot/efi
	ln -s /boot/efi esp-alias
	ln -s data-loop data-loop
	mkdir -p srv/deep srv/boot
	ln -s /srv/deep links
	ln -s /boot srv/boot/alias
	mkdir retired
	ln -s ../retired boot/old
	ln -s ../boot retired/efi
	for scenario in fstab alias duplicate explicit-default matching-override displaced-entry dangling-fstab; do
		bootfs_uuid=separate-boot
		expected_mount='mount -t ext4 -o noatime -- /dev/targetp16 /boot'
		case "$scenario" in
			fstab) bootfs_uuid=; echo 'LABEL=BOOT //boot/ ext4 noatime 0 2' >etc/guest-fstab ;;
			alias)
				bootfs_uuid=
				printf '%s\n' 'LABEL=BOOT /links/../boot/alias ext4 noatime 0 2' \
					'LABEL=OTHER /boot/old/efi vfat ro 0 2' \
					'LABEL=EFI /esp-alias vfat defaults 0 2' \
					'LABEL=DATA /data-loop ext4 nofail 0 2' \
					'LABEL=FONTS /boot/grub/fonts ext4 defaults 0 2' \
					'LABEL=EFI /boot/efi/loader vfat defaults 0 2' >etc/guest-fstab ;;
			duplicate)
				bootfs_uuid=
				mv boot/grub boot/old-grub
				expected_mount='mount -t ext4 -o nodev,noatime,errors=remount-ro -- /dev/targetp16 /boot'
				printf '%s\n' 'LABEL=BOOT /boot-alias ext4 nodev,noatime,errors=remount-ro 0 2' \
					'UUID=separate-boot /boot ext4 noatime,nodev,errors=remount-ro 0 2' >etc/guest-fstab ;;

			explicit-default)
				bootfs_uuid=
				expected_mount='mount -t ext4 -o defaults -- /dev/targetp16 /boot'
				printf '%s\n' 'LABEL=BOOT /boot ext4 defaults' \
					'LABEL=BOOT /boot-alias ext4 defaults,suid' >etc/guest-fstab ;;
			matching-override)
				printf '%s\n' 'LABEL=OTHER /boot ext4 ro 0 2' \
					'/dev/disk/by-uuid/separate-boot /boot-alias ext4 noatime 0 2' >etc/guest-fstab ;;
			displaced-entry)
				echo 'LABEL=OTHER /boot ext4 ro 0 2' >etc/guest-fstab
				expected_mount='mount -- /dev/targetp16 /boot' ;;
			dangling-fstab)
				rm etc/fstab
				ln -s missing/guest-fstab etc/fstab
				expected_mount='mount -- /dev/targetp16 /boot' ;;
		esac
		set_blkid_result 0 /dev/targetp16 ""
		echo original >"$boot/grub/grub.cfg"
		: >"$actions"
		modify_grub_cfg >/dev/null || fail "could not regenerate via $scenario"
		assert_eq "actions via $scenario" \
			"$expected_mount"$'\nesp\nupdate-grub\ndetach-esp\numount /boot' "$(<"$actions")"
		assert_eq "selected /boot via $scenario" generated "$(<"$boot/grub/grub.cfg")"
		if [[ "$scenario" == duplicate ]]; then
			[[ ! -e boot/grub ]] || fail "created a menu on the covered root filesystem"
			mv boot/old-grub boot/grub
		fi
		assert_eq "root underlay via $scenario" stale "$(<boot/grub/grub.cfg)"
	done
	rm etc/fstab
	ln -s guest-fstab etc/fstab
	(
		bootfs_uuid=
		mkdir "$boot/retired"
		ln -s grub "$boot/menu-dir"
		for layout in separate root; do
			: >"$actions"
			if [[ "$layout" == separate ]]; then
				printf '%s\n' 'LABEL=BOOT /boot ext4 noatime' 'LABEL=MENU /boot/retired/../menu-dir ext4 defaults' >etc/guest-fstab
				expected_actions=$'mount -t ext4 -o noatime -- /dev/targetp16 /boot\numount /boot'
			else
				mv boot/grub boot/underlay
				echo 'LABEL=MENU /boot/grub ext4 defaults' >etc/guest-fstab
				expected_actions=
			fi
			if modify_grub_cfg >/dev/null 2>"$stderr_file"; then fail "accepted a separate menu on $layout boot"; fi
			assert_stderr_contains 'Guest fstab declares a separate /boot/grub mount'
			assert_eq "separate menu stops before ESP, GRUB and firmware on $layout boot" "$expected_actions" "$(<"$actions")"
		done
		mv boot/underlay boot/grub
	) || exit $?
	# A failed fstab read must stop imaging before any mount or firmware update.
	echo '/dev/disk/by-uuid/separate-boot /boot ext4 noatime 0 2' >etc/guest-fstab
	: >"$actions"
	(
		findmnt() { return 1; }
		if modify_grub_cfg >/dev/null 2>"$stderr_file"; then fail "ignored unreadable fstab"; fi
		assert_stderr_contains "Cannot read boot mount declarations"
		[[ ! -s "$actions" ]] || fail "unreadable options reached mount, GRUB or firmware"
	) || exit $?

	# The same device with two different mount options has no single guest /boot.
	printf '%s\n' 'UUID=separate-boot /boot ext4 ro 0 2' \
		'UUID=separate-boot /boot-alias ext4 noatime 0 2' >etc/guest-fstab
	for bootfs_uuid in '' separate-boot; do
		: >"$actions"
		if modify_grub_cfg >/dev/null 2>"$stderr_file"; then fail "accepted conflicting /boot options"; fi
		assert_stderr_contains 'Conflicting guest /boot declarations'
		[[ ! -s "$actions" ]] || fail "conflicting declarations reached mount, GRUB or firmware"
	done

	bootfs_uuid=
	for row in 'LABEL=OTHER /boot-alias ext4 noatime' 'LABEL=BOOT /boot-alias xfs noatime' \
		'LABEL=BOOT /boot-alias ext4 noatime,errors=continue'; do
		printf '%s\n' 'LABEL=BOOT /boot ext4 noatime' "$row" >etc/guest-fstab
		: >"$actions"
		if modify_grub_cfg >/dev/null 2>"$stderr_file"; then fail "accepted conflicting row: $row"; fi
		assert_stderr_contains 'Conflicting guest /boot declarations'
		[[ ! -s "$actions" ]] || fail "conflicting row reached mount, GRUB or firmware: $row"
	done

	printf '%s\n' 'LABEL=BOOT /boot ext4 shared,private' \
		'LABEL=BOOT /boot-alias ext4 private,shared' >etc/guest-fstab
	: >"$actions"
	if modify_grub_cfg >/dev/null 2>"$stderr_file"; then fail "ignored mount propagation order"; fi
	assert_stderr_contains 'Conflicting guest /boot declarations'
	[[ ! -s "$actions" ]] || fail "conflicting propagation flags reached mount or firmware"

	printf '%s\n' 'LABEL=ROOT / ext4 defaults' 'LABEL=BOOT /boot' >etc/guest-fstab
	: >"$actions"
	if modify_grub_cfg >/dev/null 2>"$stderr_file"; then fail "ignored a malformed boot declaration"; fi
	assert_stderr_contains 'Cannot read boot mount declarations'
	[[ ! -s "$actions" ]] || fail "malformed row reached mount, GRUB or firmware"

	bootfs_uuid=
	echo 'LABEL=BOOT /boot-alias ext4 rw,noatime,ro 0 2' >etc/guest-fstab
	: >"$actions"
	if modify_grub_cfg >/dev/null 2>"$stderr_file"; then fail "accepted read-only /boot"; fi
	assert_stderr_contains 'Guest /boot is read-only'
	[[ ! -s "$actions" ]] || fail "read-only /boot reached mount, GRUB or firmware"

	bootfs_uuid=separate-boot
	echo '/dev/disk/by-id/imager-test-missing /boot ext4 ro' >etc/guest-fstab
	: >"$actions"
	if modify_grub_cfg >/dev/null 2>"$stderr_file"; then fail "ignored an unidentified guest boot device"; fi
	assert_stderr_contains 'Cannot tell whether guest /boot source'
	[[ ! -s "$actions" ]] || fail "unidentified boot device reached mount, GRUB or firmware"

	bootfs_uuid=
	printf '%s\n' 'LABEL=ROOT / ext4 defaults' 'LABEL=EFI /boot/efi vfat umask=0077' \
		'LABEL=OLD /boot/retired/../grub ext4 nofail' >etc/guest-fstab
	: >"$actions"
	modify_grub_cfg >/dev/null || fail "root-backed update-grub failed"
	assert_eq "root-backed actions" $'esp\nupdate-grub\ndetach-esp' "$(<"$actions")"
	assert_eq "active root-backed menu" generated "$(<boot/grub/grub.cfg)"

	bootfs_uuid=separate-boot
	expected_mount='mount -- /dev/targetp16 /boot'
	set_blkid_result 2 "" ""
	: >"$actions"
	if modify_grub_cfg >/dev/null 2>&1; then fail "ignored unresolved boot UUID"; fi
	[[ ! -s "$actions" ]] || fail "unresolved boot UUID reached mount, GRUB or firmware"
	set_blkid_result 0 /dev/targetp16 ""
	boot_mount_status=32
	: >"$actions"
	if modify_grub_cfg >/dev/null 2>&1; then fail "ignored failed boot mount"; fi
	assert_eq "failed boot mount actions" "$expected_mount" "$(<"$actions")"
	boot_mount_status=partial
	: >"$actions"
	if modify_grub_cfg >/dev/null 2>&1; then fail "ignored a mount failure after attachment"; fi
	assert_eq "partially successful mount is released" "$expected_mount"$'\numount /boot' "$(<"$actions")"

	(
		bootfs_uuid=
		echo 'LABEL=BOOT /boot ext4 nofail 0 2' >etc/guest-fstab
		boot_mount_status=nofail
		: >"$actions"
		if modify_grub_cfg >/dev/null 2>&1; then fail "nofail allowed an absent boot mount"; fi
		assert_eq "absent mount stops before ESP and GRUB" \
			'mount -t ext4 -o nofail -- /dev/targetp16 /boot' "$(<"$actions")"
	) || exit $?
	: >etc/guest-fstab
	boot_mount_status=0
	esp_status=32
	echo unchanged >"$boot/grub/grub.cfg"
	: >"$actions"
	if modify_grub_cfg >/dev/null 2>&1; then fail "ignored failed ESP mount"; fi
	assert_eq "failed ESP mount actions" "$expected_mount"$'\nesp\numount /boot' "$(<"$actions")"
	assert_eq "ESP failure restored root" generated "$(<boot/grub/grub.cfg)"
	assert_eq "ESP failure preserved active menu" unchanged "$(<"$boot/grub/grub.cfg")"

	esp_status=0
	(
		generator_status=23
		: >"$actions"
		modify_grub_cfg >/dev/null 2>&1
		assert_eq "update-grub failure status" 23 "$?"
		assert_eq "failed generator releases its mounts before returning" \
			"$expected_mount"$'\nesp\nupdate-grub\ndetach-esp\numount /boot' "$(<"$actions")"
	) || exit $?
	(
		# The ESP can live outside /boot, so a successful boot detach does
		# not tell us whether we released the ESP.
		mount_efi() { efi_mountpoint=./esp; echo esp >>"$actions"; }
		injected_esp_umount_status=32
		post_mountpoint_status=1
		: >"$actions"
		modify_grub_cfg >/dev/null 2>&1
		assert_eq "busy ESP stops imaging" 32 "$?"
		assert_eq "busy ESP still releases the verified boot mount" \
			"$expected_mount"$'\nesp\nupdate-grub\ndetach-esp\numount /boot' "$(<"$actions")"
		[[ ! -d "$covered" ]] || fail "left the boot filesystem mounted"
	) || exit $?
	injected_umount_status=32
	: >"$actions"
	modify_grub_cfg >/dev/null 2>&1
	assert_eq "failed boot unmount" 32 "$?"
	assert_eq "last cleanup action" 'umount /boot' "$(tail -1 "$actions")"
) || exit $?

echo "modify_grub_template: keeps the effective kernel arguments and replaces consoles"
(
	grub_root="$temp_dir/grub-root"
	grub_file="$grub_root/etc/default/grub"
	mkdir -p "$grub_root/etc/default"
	grub_function=$(declare -f guest_realpath modify_grub_template)
	eval "${grub_function//\/mnt/$grub_root}"
	serial_port=ttyS0
	serial_port_num=0
	chroot() { shift; "${@//\/etc\/default\/grub/$grub_file}"; }
	while IFS='|' read -r template expected_args; do
		printf '%b' "$template" >"$grub_file"
		modify_grub_template || fail "rejected [$template]"
		assert_eq "effective arguments of [$template]" \
			"console=tty0 console=ttyS0,115200${expected_args:+ $expected_args}" \
			"$(GRUB_DEVICE_UUID=abc-123 sh -c '. "$1"; set -- $GRUB_CMDLINE_LINUX; printf %s "$*"' sh "$grub_file")"
	done <<-'CASES'
	GRUB_TIMEOUT=0\n|
	GRUB_CMDLINE_LINUX="loglevel=3"|loglevel=3
	GRUB_CMDLINE_LINUX="console=tty0 console=ttyS1,9600n8"\n|
	GRUB_CMDLINE_LINUX="console=ttyS1\tquiet console=tty1"\n|quiet
	GRUB_CMDLINE_LINUX="consoleblank=0 netconsole=@/eth0,@10.0.0.1/"\n|consoleblank=0 netconsole=@/eth0,@10.0.0.1/
	export GRUB_CMDLINE_LINUX='option="$value" path=a\\b tag=`id`#suffix' # note\n|option="$value" path=a\b tag=`id`#suffix
	GRUB_CMDLINE_LINUX="quiet"\nGRUB_CMDLINE_LINUX="loglevel=3"\n|loglevel=3
	GRUB_CMDLINE_LINUX="quiet"\nGRUB_CMDLINE_LINUX="$GRUB_CMDLINE_LINUX loglevel=3"\n|quiet loglevel=3
	GRUB_CMDLINE_LINUX="quiet \\\nloglevel=3"\n|quiet loglevel=3
	GRUB_CMDLINE_LINUX="resume=UUID=$GRUB_DEVICE_UUID"\n|resume=UUID=abc-123
	GRUB_CMDLINE_LINUX="quiet console=ttyS1 -- debug"\n|quiet -- debug
	NOT_MOUNTED_YET=$(false)\nGRUB_CMDLINE_LINUX="quiet"\n|quiet
	EXTRA='note="keep console=ttyS1 safe"'\nGRUB_CMDLINE_LINUX="quiet $EXTRA console=ttyS1"\n|quiet note="keep console=ttyS1 safe"
	CASES
	ln -s "$(type -P false)" "$grub_root/sed"
	! PATH="$grub_root:$PATH" modify_grub_template 2>/dev/null || fail "hid a failed console filter"
	printf 'GRUB_CMDLINE_LINUX="ro_arg=1"\n' >"$grub_file"
	modify_grub_template
	sed -i 's/GRUB_CMDLINE_LINUX="[^"]*/& iommu=pt/' "$grub_file"
	assert_eq "unanchored tenant edit" "console=tty0 console=ttyS0,115200 ro_arg=1 iommu=pt iommu=pt" \
		"$(sh -c '. "$1"; printf %s "$GRUB_CMDLINE_LINUX"' sh "$grub_file")"
	for template in 'GRUB_CMDLINE_LINUX="quiet\n' 'GRUB_CMDLINE_LINUX="console=tty0 console=ttyS0,115200"\nreturn 0\n'; do
		printf '%b' "$template" >"$grub_file"
		! modify_grub_template 2>/dev/null || fail "accepted [$template] without the NICo settings"
	done
	mkdir "$grub_file.d"
	while IFS='|' read -r result drop_in; do
		printf 'GRUB_CMDLINE_LINUX="quiet"\n' >"$grub_file"
		printf '%s\n' "$drop_in" >"$grub_file.d/50-test.cfg"
		status=accepted
		modify_grub_template 2>/dev/null || status=rejected
		assert_eq "grub.d file [$drop_in]" "$result" "$status"
	done <<-'CASES'
	accepted|GRUB_CMDLINE_LINUX_DEFAULT="console=tty1 console=ttyS0" GRUB_TERMINAL=console
	accepted|GRUB_CMDLINE_LINUX="$GRUB_CMDLINE_LINUX iommu=pt"
	accepted|GRUB_CMDLINE_LINUX="audit=1 $GRUB_CMDLINE_LINUX -- debug"
	accepted|GRUB_CMDLINE_LINUX="note=\"keep -- text\" $GRUB_CMDLINE_LINUX"
	rejected|GRUB_CMDLINE_LINUX="iommu=pt"
	rejected|GRUB_CMDLINE_LINUX="note=\"$GRUB_CMDLINE_LINUX\""
	rejected|GRUB_CMDLINE_LINUX="audit=1 -- $GRUB_CMDLINE_LINUX"
	CASES
	rm -r "$grub_file.d"
	# An absolute link names a guest file. Outside the guest it does not exist.
	printf 'GRUB_CMDLINE_LINUX="quiet"\n' >"$grub_root/etc/grub.real"
	ln -sf /etc/grub.real "$grub_file"
	(
		chroot() { shift; "${@//\/etc\/default\/grub/$grub_root/etc/grub.real}"; }
		serial_port=ttyS1
		serial_port_num=1
		modify_grub_template
	) || fail "rejected a symlinked template"
	assert_eq "symlinked template on ttyS1" \
		"console=tty0 console=ttyS1,115200 quiet|serial --speed=115200 --unit=1 --word=8 --parity=no --stop=1|serial" \
		"$(sh -c '. "$1"; printf "%s|%s|%s" "$GRUB_CMDLINE_LINUX" "$GRUB_SERIAL_COMMAND" "$GRUB_TERMINAL"' sh "$grub_root/etc/grub.real" | tr -s ' ')"
	rm "$grub_file"
	printf 'GRUB_CMDLINE_LINUX="console=tty0 console=ttyS0,115200 quiet"\n' >"$grub_file"
	cat() { return 1; }
	! modify_grub_template || fail "ignored a failed append"
) || fail "GRUB template rewrite failed"

echo "verify_sha: accepts a matching digest for every supported length"
probe_file="$temp_dir/probe.bin"
printf 'probe data\n' >"$probe_file"
file="$probe_file"
for digest_tool in sha1sum sha256sum sha384sum sha512sum; do
	probe_sha=$("$digest_tool" "$probe_file")
	verify_sha "${probe_sha%% *}" >/dev/null 2>&1 ||
		fail "verify_sha rejected a matching $digest_tool digest"
done

echo "verify_sha: sha256-prefixed image digest"
probe_sha1=$(sha1sum "$probe_file")
for invalid_digest in "${probe_sha1%% *}" "$(printf '%064d' 0 | tr 0 z)"; do
	: >"$log_output"
	if verify_sha "sha256:$invalid_digest" >/dev/null 2>&1; then
		fail "verify_sha accepted an invalid SHA-256 digest"
	fi
	assert_log_contains "Invalid SHA-256 digest"
done

echo "verify_sha: mismatching checksum"
if verify_sha "$(printf '%064d' 0)" >/dev/null 2>&1; then
	fail "mismatching sha verification succeeded unexpectedly"
fi

echo "main: verify direct and distro image checksums before disk selection"
(
	source "$script_under_test"
	cd "$temp_dir" || exit 1
	log_output="$temp_dir/main-digest.log"
	probe_sha=$(sha256sum "$probe_file")
	matching_digest=${probe_sha%% *}
	wrong_digest=$(printf '%064d' 0)
	direct_url=https://images.example/image.qcow2
	release_url=https://cloud-images.ubuntu.com/releases/noble/release
	distro_file=ubuntu-24.04-server-cloudimg-amd64.img
	uname() { echo x86_64; }
	get_serial_port() { :; }
	read() { kernel_arguments=("${boot_args[@]}"); }
	curl_download() {
		local request=$1
		shift
		while [[ $# -gt 1 && $1 != --output ]]; do shift; done
		[[ $# -ge 2 && $1 == --output ]] || return 1
		local destination=$2
		case "$request" in
			"$release_url/SHA256SUMS")
				[[ $destination == shafile ]] || return 1
				printf '%s  %s\n' "$digest" "$distro_file" >"$destination" ;;
			"$direct_url"|"$release_url/$distro_file")
				[[ $destination == "${request##*/}" ]] || return 1
				cp "$probe_file" "$destination" ;;
			*) return 1 ;;
		esac
	}
	find_bootdisk() {
		touch "$temp_dir/disk-probed"
		image_disk="$temp_dir/missing-disk"
	}
	for scenario in direct-match direct-mismatch distro-match distro-mismatch; do
		digest=$matching_digest
		if [[ $scenario == *-mismatch ]]; then digest=$wrong_digest; fi
		if [[ $scenario == distro-* ]]; then
			boot_args=(image_distro_name=ubuntu image_distro_version=24.04)
		else
			boot_args=("image_url=$direct_url" "image_sha=sha256:$digest")
		fi
		rm -f "$temp_dir/disk-probed"
		output=$(main 2>&1)
		assert_eq "$scenario main status" 1 "$?"
		if [[ $scenario == *-match ]]; then
			[[ -f "$temp_dir/disk-probed" ]] || fail "matching checksum stopped before disk selection"
			[[ $output == *"Image disk $temp_dir/missing-disk does not exist"* ]] ||
				fail "$scenario did not reach the missing test disk"
		else
			[[ ! -e "$temp_dir/disk-probed" ]] || fail "$scenario reached disk selection"
			[[ $output == *"Image checksum validation failed"* ]] ||
				fail "$scenario did not report a checksum failure"
		fi
	done
) || exit $?

echo "verify_sha: unknown digest length"
if verify_sha "short" >/dev/null 2>&1; then
	fail "invalid sha digest length succeeded unexpectedly"
fi

echo "curl_url: preserves failure exit code"
mock_failing_curl() {
	return "$curl_failure_status"
}
curl() {
	mock_failing_curl
}
for curl_failure_status in 22 60; do
	curl_url "https://example.com/fail.qcow2" >/dev/null 2>&1
	assert_eq "curl_url failure status" "$curl_failure_status" "$?"
done

unset -f curl

echo "write_image_to_disk: returns qemu-img's failure, not tee's success"
qemu-img() { echo "qemu-img: Could not open input" >&2; return 1; }
file="$temp_dir/missing.qcow2"
image_disk="$temp_dir/disk.raw"
write_image_to_disk >/dev/null 2>&1
assert_eq "write_image_to_disk failure status" 1 "$?"
assert_log_contains "Imaging failed 1"
unset -f qemu-img

echo "write_image_to_disk: anchors an OCI blob name so qemu-img does not read sha256: as a protocol"
qemu_img_input="$temp_dir/qemu-img-input"
qemu-img() {
	# record the input path in a file
	printf '%s' "$7" >"$qemu_img_input"
	return 0
}
file="sha256:0123456789abcdef"
write_image_to_disk >/dev/null 2>&1
assert_eq "write_image_to_disk OCI blob status" 0 "$?"
assert_eq "write_image_to_disk OCI blob input path" "./sha256:0123456789abcdef" "$(cat "$qemu_img_input")"
file="$temp_dir/image.qcow2"
write_image_to_disk >/dev/null 2>&1
assert_eq "write_image_to_disk absolute input path" "$temp_dir/image.qcow2" "$(cat "$qemu_img_input")"
unset -f qemu-img

# get_distro_image writes shafile to the working directory, so run it in temp_dir.
distro_workdir="$temp_dir/distro"
mkdir -p "$distro_workdir"
pushd "$distro_workdir" >/dev/null || fail "cannot enter $distro_workdir"
distro_name="ubuntu"
distro_version="24.04"
case "$(uname -m)" in
	x86_64) distro_arch=amd64 ;;
	aarch64) distro_arch=arm64 ;;
	*) distro_arch=$(uname -m) ;;
esac

echo "get_distro_image: fails when the checksum download fails, even with a stale shafile"
printf '%064d *ubuntu-24.04-server-cloudimg-%s.img\n' 1 "$distro_arch" >shafile
curl() { return 1; }
if get_distro_image >/dev/null 2>&1; then
	fail "get_distro_image used a stale shafile after the download failed"
fi
assert_log_contains "Failed to download checksum file"

echo "get_distro_image: fails when shafile has no entry for the image"
curl() { : >shafile; return 0; }
if get_distro_image >/dev/null 2>&1; then
	fail "get_distro_image succeeded when the checksum was missing"
fi
assert_log_contains "not found in"

for distro_name in ubuntu debian; do
	case "$distro_name" in
		ubuntu)
			distro_version=22.04
			image_name="ubuntu-22.04-server-cloudimg-$distro_arch.img"
			digest_tool=sha256sum
			;;
		debian)
			distro_version=12
			image_name="debian-12-generic-$distro_arch-daily.qcow2"
			digest_tool=sha512sum
			;;
	esac
	printf 'target image\n' >"$image_name"
	printf 'old image\n' >"$image_name.old"
	good_digest=$("$digest_tool" "$image_name")
	good_digest=${good_digest%% *}
	bad_digest=$("$digest_tool" "$image_name.old")
	bad_digest=${bad_digest%% *}
	for manifest_case in neighbour text binary missing; do
		echo "get_distro_image: $distro_name checksum $manifest_case"
		marker='*'
		if [ "$manifest_case" == text ]; then
			marker=' '
		fi
		curl() {
			: >shafile
			if [ "$manifest_case" == neighbour ] || [ "$manifest_case" == missing ]; then
				printf '%s *%s.old\n' "$bad_digest" "$image_name" >>shafile
			fi
			if [ "$manifest_case" != missing ]; then
				printf '%s %s%s\n' "$good_digest" "$marker" "$image_name" >>shafile
			fi
		}
		if [ "$manifest_case" == missing ]; then
			if get_distro_image >/dev/null 2>&1; then
				fail "$distro_name accepted a neighbouring filename without an exact entry"
			fi
			assert_eq "$distro_name missing checksum" "" "$image_sha"
			assert_log_contains "Checksum for $image_name not found in"
		else
			get_distro_image >/dev/null 2>&1 || fail "$distro_name checksum lookup failed"
			assert_eq "$distro_name $manifest_case digest" "$good_digest" "$image_sha"
			verify_sha "$image_sha" >/dev/null 2>&1 || fail "$distro_name image verification failed"
		fi
	done
done

popd >/dev/null || fail "cannot leave $distro_workdir"
unset -f curl
distro_name=
distro_version=

echo "entrypoint: reboot suppression on failed main"
entrypoint_test_script="$temp_dir/test_entrypoint.sh"
cat << 'EOF' > "$entrypoint_test_script"
#!/bin/bash
log_output=/dev/null
main() { return 1; }
systemctl() { echo "unexpected systemctl call: $*" >&2; return 0; }
EOF
sed -n '/^if \[\[ "\${BASH_SOURCE\[0\]}" == "\$0" \]\]; then/,$p' "$script_under_test" >> "$entrypoint_test_script"
chmod +x "$entrypoint_test_script"
entrypoint_output=$("${BASH:-bash}" "$entrypoint_test_script" 2>&1)
entrypoint_status=$?
assert_eq "entrypoint failure status" 1 "$entrypoint_status"
if [[ "$entrypoint_output" == *Rebooting* || "$entrypoint_output" == *"unexpected systemctl call"* ]]; then
	fail "entrypoint attempted reboot after main failed: $entrypoint_output"
fi
if [[ ! "$entrypoint_output" =~ "Imaging failed; reboot suppressed" ]]; then
	fail "entrypoint did not indicate reboot was suppressed: $entrypoint_output"
fi

echo "entrypoint: reboots on successful main"
entrypoint_success_script="$temp_dir/test_entrypoint_success.sh"
cat << 'EOF' > "$entrypoint_success_script"
#!/bin/bash
log_output=/dev/null
main() { return 0; }
systemctl() { echo "systemctl called: $*"; return 0; }
EOF
sed -n '/^if \[\[ "\${BASH_SOURCE\[0\]}" == "\$0" \]\]; then/,$p' "$script_under_test" >> "$entrypoint_success_script"
chmod +x "$entrypoint_success_script"
entrypoint_success_output=$("${BASH:-bash}" "$entrypoint_success_script" 2>&1)
entrypoint_success_status=$?
assert_eq "entrypoint success status" 0 "$entrypoint_success_status"
if [[ ! "$entrypoint_success_output" =~ "Rebooting" ]]; then
	fail "entrypoint did not reboot after main succeeded: $entrypoint_success_output"
fi
if [[ ! "$entrypoint_success_output" =~ "systemctl called: reboot" ]]; then
	fail "entrypoint did not invoke systemctl reboot: $entrypoint_success_output"
fi

echo "disk imaging identifier tests passed"
