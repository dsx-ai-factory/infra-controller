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

# Requires GNU bash 4.3 or newer: the script under test uses `local -n`
# namerefs, which Apple's default /bin/bash 3.2 does not support. The guest
# path tests also require dpkg-realpath from dpkg.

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
		MAJ:MIN:/dev/targetp16) echo '259:16' ;;
		MAJ:MIN:/dev/targetp2|MAJ:MIN:/dev/disk/by-id/guest-part2) echo '259:2' ;;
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
assert_parsed_argument \
	'ds=nocloud;s=https://cloud.example/data?token=a=b' \
	cloud_init_url \
	'https://cloud.example/data?token=a=b'
assert_parsed_argument \
	'ds=nocloud-net;s=https://cloud.example/data?token=c=d' \
	cloud_init_url \
	'https://cloud.example/data?token=c=d'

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
image_disk=
if ( find_bootdisk ) >/dev/null 2>&1; then
	fail "bootdisk selection accepted an empty disk inventory"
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

# Exercise main's provisioning decisions with disk operations stubbed and the real cloud-init downloader.
echo "main: cloud-init download, root mount and GRUB failure handling"
run_main_failure_tests() (
	local cloud_init_function grub_enabled=no root_present=yes
	cloud_init_function=$(declare -f add_cloud_init)
	eval "${cloud_init_function//\/mnt/$temp_dir/cloud-root}"
	function [() {
		if [[ "$1" == -b ]]; then [[ "$root_present" == yes ]]; return; fi
		if [[ "$1" == '!' && "${2-}" == -b ]]; then return 1; fi
		builtin [ "$@"
	}
	get_serial_port() { :; }
	read() {
		kernel_arguments=(image_url=https://images.example/image.qcow2 image_disk=/dev/test
			'ds=nocloud-net;s=https://cloud.example/seed' update_grub_template="$grub_enabled" update_grub_cfg="$grub_enabled" insecure_tls=yes)
	}
	readlink() { printf '%s\n' /dev/test; }
	lsblk() { printf '%s\n' disk; }
	precheck_image_identifiers() { :; }
	write_image_to_disk() { :; }
	curl_url() { :; }
	sgdisk() { :; }
	partprobe() { :; }
	pvscan() { :; }
	vgscan() { :; }
	lvscan() { :; }
	udevadm() { :; }
	get_root_dev() { root_dev=/dev/test1; }
	mount() { :; }
	umount() { printf '%s\n' "$*" >>"$temp_dir/unmounts"; }
	add_testing_user() { touch "$temp_dir/provisioning-continued"; }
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
	grub_enabled=yes
	root_mount_status=32
	mount() { echo "$*" >>"$temp_dir/grub-main-actions"; return "$root_mount_status"; }
	modify_grub_template() { echo template >>"$temp_dir/grub-main-actions"; }
	modify_grub_cfg() { echo "GRUB $1" >>"$temp_dir/grub-main-actions"; return 7; }
	: >"$temp_dir/grub-main-actions"
	: >"$temp_dir/cloud-downloads"
	root_present=no
	if main >/dev/null 2>&1; then fail "main ignored the vanished root device"; fi
	assert_eq "vanished root stops mounting" "" "$(cat "$temp_dir/grub-main-actions")"
	root_present=yes
	if main >/dev/null 2>&1; then fail "main ignored the failed root mount"; fi
	assert_eq "failed root mount stops GRUB" "/dev/test1 /mnt" "$(cat "$temp_dir/grub-main-actions")"
	root_mount_status=0
	: >"$temp_dir/grub-main-actions"
	: >"$temp_dir/unmounts"
	if main >/dev/null 2>&1; then fail "main ignored failed GRUB generation"; fi
	assert_eq "main requests generation in mounted root" $'/dev/test1 /mnt\ntemplate\nGRUB /mnt' "$(cat "$temp_dir/grub-main-actions")"
	assert_eq "root released after generation failure" /mnt "$(cat "$temp_dir/unmounts")"
	assert_eq "failed GRUB stops provisioning" "" "$(cat "$temp_dir/cloud-downloads")"
)
run_main_failure_tests || exit $?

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

image_root="$temp_dir/boot-root"
mkdir -p "$image_root/etc"
fstab="$image_root/etc/fstab"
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

# Use the fixture root as a guest prefix, as /mnt/data does in production.
assert_eq "guest path sharing the image root prefix" "$image_root$image_root/data" "$(guest_path "$image_root" "$image_root/data")"

echo "fstab: dedicated /boot partition"
printf '%s\n' \
	'# /etc/fstab: static file system information.' \
	'' \
	'LABEL=cloudimg-rootfs	/	ext4	discard,commit=30,errors=remount-ro	0 1' \
	'LABEL=UEFI	/boot/efi	vfat	umask=0077	0 1' \
	'#LABEL=OLDBOOT	/boot	ext4	defaults	0 2' \
	'   LABEL=BOOT	/boot/	ext4	defaults,x-systemd.device-timeout=30	0 2  ' \
	'none	/tmp	tmpfs	defaults	0 0' \
	'LABEL=DATA /data ext4 nofail' >"$fstab"
ln -s /data "$image_root/data"
set_blkid_result 0 "/dev/targetp16" ""
resolve_boot_partition "$image_root" >/dev/null ||
	fail "resolve_boot_partition failed on a split /boot image"
assert_eq "split /boot partition" "/dev/targetp16" "$boot_part"
grep -Fxq "LABEL=BOOT" "$temp_dir/blkid-args" || fail "fstab selected the wrong mountpoint"
assert_eq "split /boot source" "fstab" "$boot_part_source"
assert_log_contains "Resolved /boot from $fstab to /dev/targetp16"
ln -s /data "$image_root/boot"
if resolve_boot_partition "$image_root" >/dev/null 2>&1; then
	fail "unresolvable requested /boot was accepted"
fi
rm -- "$image_root/boot"

echo "fstab: PARTLABEL source with octal escapes"
printf '%s\n' 'PARTLABEL=boot\055fs\0401\134055	/boot	ext4	defaults	0 2' >"$fstab"
set_blkid_result 0 "/dev/targetp16" ""
resolve_boot_partition "$image_root" >/dev/null || fail "PARTLABEL /boot entry was not resolved"
assert_eq "escaped PARTLABEL device" /dev/targetp16 "$boot_part"
grep -Fxq -- 'PARTLABEL=boot-fs 1\055' "$temp_dir/blkid-args" || fail "wrong octal decoding for PARTLABEL"

# After fstab field decoding, only the udev alias needs a second decode.
assert_eq "udev label path" "LABEL=\"'MY ESP\"" "$(fstab_identifier '/dev/disk/by-label/\x27MY\x20ESP' "$fstab" /boot/efi)"
assert_eq "literal label escape" 'LABEL=MY\x20ESP' "$(fstab_identifier 'LABEL=MY\x20ESP' "$fstab" /boot/efi)"

echo "fstab: Ubuntu /boot UUID device path"
boot_uuid=12345678-1234-5678-9abc-123456789abc
printf '%s\n' "/dev/disk/by-uuid/$boot_uuid /boot ext4 defaults 0 2" >"$fstab"
set_blkid_result 0 "/dev/targetp16" ""
resolve_boot_partition "$image_root" >/dev/null ||
	fail "UUID device-path /boot entry was not resolved"
assert_eq "UUID device-path partition" "/dev/targetp16" "$boot_part"
assert_eq "UUID device-path source" "fstab" "$boot_part_source"
grep -Fxq -- "UUID=$boot_uuid" "$temp_dir/blkid-args" ||
	fail "UUID device path was not resolved by its filesystem identifier"
set_blkid_result 0 "/dev/otherp1" ""
if resolve_boot_partition "$image_root" >/dev/null 2>&1; then
	fail "UUID device path on another disk was accepted"
fi
assert_log_contains \
	"Device /dev/otherp1 with UUID=$boot_uuid is not exclusively backed by image disk /dev/target"

echo "fstab: /boot on another disk"
printf '%s\n' 'LABEL=BOOT	/boot	ext4	defaults	0 2' >"$fstab"
set_blkid_result 0 "/dev/otherp1" ""
if resolve_boot_partition "$image_root" >/dev/null 2>&1; then
	fail "off-target /boot was accepted"
fi
assert_log_contains \
	"Device /dev/otherp1 with LABEL=BOOT is not exclusively backed by image disk /dev/target"

echo "fstab: /boot inside the root filesystem"
printf '%s\n' 'LABEL=cloudimg-rootfs	/	ext4	defaults	0 1' >"$fstab"
set_blkid_result 2 "" ""
resolve_boot_partition "$image_root" >/dev/null ||
	fail "resolve_boot_partition failed on a merged /boot image"
assert_eq "merged /boot partition" "" "$boot_part"
assert_eq "merged /boot source" "" "$boot_part_source"
assert_log_contains "$fstab has no /boot entry"

echo "fstab: device path source"
printf '%s\n' '/dev/sda2	/boot	ext4	defaults	0 2' >"$fstab"
set_blkid_result 2 "" ""
if resolve_boot_partition "$image_root" >/dev/null 2>"$stderr_file"; then
	fail "device-path /boot source was accepted"
fi
assert_eq "device-path partition" "" "$boot_part"
assert_eq "device-path source" "" "$boot_part_source"
assert_stderr_contains "names /boot by [/dev/sda2], which cannot be resolved on /dev/target"

echo "fstab: unsupported source"
printf '%s\n' 'none	/boot	tmpfs	defaults	0 0' >"$fstab"
set_blkid_result 2 "" ""
if resolve_boot_partition "$image_root" >/dev/null 2>"$stderr_file"; then
	fail "unsupported /boot source was accepted"
fi
assert_eq "unsupported-source partition" "" "$boot_part"
assert_stderr_contains "names /boot by [none], which cannot be resolved on /dev/target"

echo "fstab: missing"
rm -f "$fstab"
root_dev=/dev/target3
set_blkid_result 2 "" ""
resolve_boot_partition "$image_root" >/dev/null ||
	fail "resolve_boot_partition failed without an fstab"
assert_eq "missing-fstab fallback" "/dev/target1" "$boot_part"
assert_eq "missing-fstab source" "default" "$boot_part_source"
assert_log_contains "No $fstab in the image; defaulting /boot to /dev/target1"

echo "fstab: missing and partition 1 is root"
root_dev=/dev/target1
set_blkid_result 2 "" ""
resolve_boot_partition "$image_root" >/dev/null ||
	fail "resolve_boot_partition failed without an fstab when partition 1 is root"
assert_eq "root-on-p1 partition" "" "$boot_part"
assert_eq "root-on-p1 source" "" "$boot_part_source"
assert_log_contains "/dev/target1 is the root filesystem; /boot stays on it"
root_dev=

echo "bootfs_uuid overrides fstab"
printf '%s\n' 'LABEL=BOOT	/boot	ext4	defaults	0 2' >"$fstab"
bootfs_uuid=boot-override
set_blkid_result 0 "/dev/targetp2" ""
resolve_boot_partition "$image_root" >/dev/null ||
	fail "bootfs_uuid override failed"
assert_eq "override partition" "/dev/targetp2" "$boot_part"
assert_eq "override source" "override" "$boot_part_source"
grep -Fxq -- 'UUID=boot-override' "$temp_dir/blkid-args" || fail "fstab displaced the UUID override"
assert_log_contains "Resolved /boot from bootfs_uuid=boot-override to /dev/targetp2"
bootfs_uuid=

echo "modify_grub_cfg: regenerate on the selected filesystem"
(
	trace="$temp_dir/grub-actions"
	separate_boot="$image_root/test-boot-partition"
	underlay="$temp_dir/root-boot"
	efi_dev=
	efifs_uuid=
	root_dev=/dev/targetp1
	mkdir -p "$image_root"/{bin,boot/grub,dev,proc,sys} "$separate_boot/grub"
	touch "$image_root/bin/sh"
	printf '%s\n' root-original >"$image_root/boot/grub/grub.cfg"
	esp=/dev/targetp2
	default_efi_row='/dev/disk/by-label/EFI /boot/efi vfat umask=0077 0 2'
	expected_efi_options=umask=0077
	expected_boot_mount="$image_root/boot"
	expected_esp_mount="$expected_boot_mount/efi"
	guest_generator=/usr/sbin/update-grub
	bls_flag=--update-bls-cmdline
	bind_failure=
	efi_failure=0
	blkid() {
		local device
		case "$4" in
			LABEL=BOOT|UUID=boot) device=/dev/targetp16 ;;
			UUID=root|PARTUUID=root-partition) device=/dev/targetp1 ;;
			UUID=vanished|UUID=esp) device=/dev/targetp2 ;;
			LABEL=EFI|'LABEL="EFI"') device=$esp ;;
			*) return 2 ;;
		esac
		[[ -z "${7-}" || "$7" == "$device" ]] || return 2
		echo "$device"
	}
	function [() {
		if [[ "$1" == '!' && "${2-}" == -b && ( "${3-}" == /dev/targetp1 || "${3-}" == /dev/targetp16 || "${3-}" == /dev/target1 ) ]]; then return 1; fi
		builtin [ "$@"
	}
	mount() {
		if [[ "$1" == -o && "$2" == bind ]]; then
			[[ "$4" == "$image_root$3" && "$3" != "$bind_failure" ]] && touch "$4/bound"
		elif [[ "$1" == -t ]]; then
			touch "$temp_dir/efi-mount-attempt"
			[[ "$4" != *gid=bootmaint* || ${guest_mount:-} == yes ]] || return 32
			[[ $# == 6 && "$2" == vfat && "$3" == -o && "$4" == "$expected_efi_options" &&
				"$5" == /dev/targetp2 && "$6" == "$expected_esp_mount" ]] || return 32
			[[ "$efi_failure" != 1 ]] || return 32
			touch "$6/mounted"
			[[ "$efi_failure" == 0 ]] || return 32
		elif [[ "$1" == "$esp" && "$2" == "$expected_esp_mount" ]]; then
			touch "$2/mounted"
		elif [[ ( "$1" == /dev/targetp1 || "$1" == /dev/targetp16 || "$1" == /dev/target1 ) && "$2" == "$expected_boot_mount" ]]; then
			echo "mount $1" >>"$trace"
			[[ "$mount_status" == 0 ]] || return "$mount_status"
			mv "$2" "$underlay" && mv "$separate_boot" "$2"
		else
			return 1
		fi
	}
	findmnt() {
		if [[ "$2" == FSROOT,MAJ:MIN ]]; then
			printf '%s %s\n' "${esp_fsroot:-/}" "${esp_mounted_id:-259:2}"
			return
		fi
		case "$3" in
			--target)
				if [[ -d "$underlay" && ( "$4" == "$expected_boot_mount" || "$4" == "$expected_boot_mount/"* ) ]]; then
					echo 10
				else
					echo 11
				fi ;;
			--mountpoint) [[ -f "$4/mounted" ]] && echo 12 ;;
			*) return 1 ;;
		esac
	}
	umount() {
		case "$1" in
			"$expected_boot_mount") [[ ! -e "$1/efi/mounted" ]] && mv "$1" "$separate_boot" && mv "$underlay" "$1" ;;
			"$expected_esp_mount") rm -- "$1/mounted" ;;
			*) rm -- "$1/bound" ;;
		esac
	}
	chroot() {
		[[ "$1" == "$image_root" ]] || return 1
		case "$2" in
			/bin/sh)
				if [[ "$4" == 'command -v mount' ]]; then
					[[ -f "$1/bin/sh" ]] && echo /bin/mount
				else
					printf '%s\n' "$guest_generator"
				fi ;;
			/bin/mount)
				local root=$1 guest_mount=yes
				shift 2
				[[ -f "$root/dev/bound" && "$6" == "${expected_esp_mount#"$root"}" ]] || return 32
				mount "$1" "$2" "$3" "$4" "$5" "$root$6" ;;
			test)
				case "$3" in
					-f) [[ -f "$(guest_path "$1" "$4")" ]] ;;
					-L) [[ -L "$(guest_path "$1" "${4%/*}")/${4##*/}" ]] ;;
					*) return 1 ;;
				esac ;;
			readlink)
				local path
				[[ "$3" == -f ]] || return 1
				path=$(guest_path "$1" "$4") || return 1
				echo "${path#"$1"}" ;;
			/usr/sbin/update-grub)
				[[ "$#" == 2 && -f "$expected_esp_mount/mounted" ]] || return 1
				echo update-grub >>"$trace"
				[[ "$generator_status" == 0 ]] || return "$generator_status"
				echo generated >"$1/boot/grub/grub.cfg" ;;
			grub2-probe)
				[[ "$3" == --target=fs_uuid && -d "$underlay" && "$4" == /boot/* && -d "$1$4" ]] && echo b007-0001 ;;
			grub2-mkrelpath)
				[[ -d "$underlay" && "$3" == /boot/* && -d "$1$3" ]] && echo "${3#/boot}" ;;
			/usr/sbin/grub2-mkconfig)
				if [[ "$3" == --help ]]; then echo "$bls_flag"; return; fi
				local root=$1
				shift 2
				if [[ -n "$bls_flag" ]]; then [[ "$1" == "$bls_flag" ]] || return 1; shift; fi
				[[ "$#" == 2 && "$1" == -o && -e "$expected_esp_mount/mounted" ]] || return 1
				echo "$2" >>"$trace"
				[[ "$generator_status" == 0 ]] || return "$generator_status"
				echo generated >"$root$2" ;;
			*) return 1 ;;
		esac
	}
	firmware_impl=$(declare -f create_efi_boot_entry)
	create_efi_boot_entry() {
		echo entry >>"$trace"
		[[ "$efi_dev" == /dev/targetp2 && "$1" == "$expected_esp_mount" ]]
	}
	set_boot_order() { echo order >>"$trace"; }
	check_update() {
		local expected_status=$1 expected_actions=$2 result=0
		: >"$trace"
		modify_grub_cfg "$image_root" >"$temp_dir/grub-output" 2>&1 || result=$?
		[[ "$result" == "$expected_status" ]] || cat "$temp_dir/grub-output" >&2
		assert_eq "GRUB status" "$expected_status" "$result"
		assert_eq "mount, generator and firmware actions" "$expected_actions" "$(cat "$trace")"
		[[ ! -e "$separate_boot/efi/mounted" && ! -e "$expected_esp_mount/mounted" && ! -e "$underlay" && ! -e "$image_root/dev/bound" && ! -e "$image_root/proc/bound" && ! -e "$image_root/sys/bound" ]] ||
			fail "GRUB update left mounts behind"
	}

	mkdir -p "$image_root/layout/sub" "$image_root/layout/boot"
	ln -s /layout/sub "$image_root/jump"
	ln -s /boot "$image_root/layout/boot/alias"
	printf '%s\n' 'LABEL=BOOT /jump/../boot/alias ext4 defaults,x-comment="migration,subvol=old" 0 2' >"$fstab"
	mount_status=0
	generator_status=0
	# The absolute target exists only inside the guest.
	mv "$fstab" "$image_root/etc/image-fstab"
	ln -s /etc/image-fstab "$fstab"
	fstab="$image_root/etc/image-fstab"
	ln -s . "$image_root/boot/efi"
	ln -s /boot "$image_root/boot-alias"
	printf '%s\n' 'LABEL=RETIRED /retired/../boot ext4 defaults' '/dev/disk/by-label/EFI /boot-alias/efi vfat umask=0077' >>"$fstab"
	check_update 0 $'mount /dev/targetp16\nupdate-grub\nentry\norder'
	assert_eq "separate /boot received new file" generated "$(cat "$separate_boot/grub/grub.cfg")"
	assert_eq "underlying root retained old file" root-original "$(cat "$image_root/boot/grub/grub.cfg")"
	rm -- "$image_root/boot/efi" "$image_root/boot-alias"
	sed -i 's| /boot-alias/efi | /boot/efi |' "$fstab"

	rm -- "$image_root/etc/fstab"
	mv "$fstab" "$image_root/etc/fstab"
	fstab="$image_root/etc/fstab"

	(
		eval "$firmware_impl"
		mkdir -p "$separate_boot/efi/EFI/guest"
		touch "$separate_boot/efi/EFI/guest/shimx64.efi"
		uname() { echo x86_64; }
		efibootmgr() { echo "unexpected firmware call $*" >>"$trace"; return 1; }
		# The lsblk fixture has no PARTN result for the selected ESP.
		check_update 1 $'mount /dev/targetp16\nupdate-grub'
		grep -Fq 'Could not determine ESP partition number' "$temp_dir/grub-output" || fail "missing partition-number diagnostic"
		esp_fsroot=/vendor
		check_update 1 $'mount /dev/targetp16\nupdate-grub'
		grep -Fq 'whole-partition EFI mount' "$temp_dir/grub-output" || fail "subdirectory ESP was used for a firmware entry"
		esp_fsroot=/
		esp_mounted_id=259:9
		check_update 1 $'mount /dev/targetp16\nupdate-grub'
		grep -Fq 'whole-partition EFI mount of /dev/targetp2' "$temp_dir/grub-output" || fail "wrong mounted device reached firmware"
		rm -- "$separate_boot/efi/EFI/guest/shimx64.efi"
	) || fail "failed partition query changed firmware"

	generator_status=7
	check_update 7 $'mount /dev/targetp16\nupdate-grub'
	generator_status=0
	bind_failure=/proc
	rm -- "$temp_dir/efi-mount-attempt"
	check_update 1 'mount /dev/targetp16'
	[[ ! -e "$temp_dir/efi-mount-attempt" ]] || fail "failed bind reached EFI mount"
	bind_failure=
	efi_failure=1
	check_update 1 'mount /dev/targetp16'
	[[ -e "$temp_dir/efi-mount-attempt" ]] || fail "EFI mount failure was not exercised"
	efi_failure=2
	check_update 1 'mount /dev/targetp16'
	efi_failure=0
	# An explicit root-backed /boot exposes the filesystem top level there.
	printf '%s\n' 'UUID=root /boot ext4 defaults 0 0' 'UUID\075root /boot/. ext4 defaults 0 0' "$default_efi_row" >"$fstab"
	for bootfs_uuid in '' root; do
		check_update 0 $'mount /dev/targetp1\nupdate-grub\nentry\norder'
	done
	printf '%s\n' 'UUID=root /boot ext4 X-mount.subdir=/boot' >>"$fstab"
	check_update 1 ''
	grep -Fq 'Cannot read a unique /boot declaration' "$temp_dir/grub-output" || fail "conflicting options were treated as a duplicate"
	bootfs_uuid=
	printf '%s\n' 'LABEL=BOOT /boot ext4 defaults 0 2' "$default_efi_row" >"$fstab"
	esp=/dev/otherp1
	rm -- "$temp_dir/efi-mount-attempt"
	check_update 1 'mount /dev/targetp16'
	[[ ! -e "$temp_dir/efi-mount-attempt" ]] || fail "foreign ESP was mounted before validation"
	grep -Fq 'not exclusively backed by image disk' "$temp_dir/grub-output" || fail "unverified guest ESP"
	esp=/dev/targetp2
	mount_status=32
	check_update 1 'mount /dev/targetp16'
	mount_status=0
	bootfs_uuid=missing
	check_update 1 ''
	bootfs_uuid=vanished
	check_update 1 ''
	grep -Fq 'not a block device' "$temp_dir/grub-output" || fail "selected device disappeared"

	printf '%s\n' 'LABEL=BOOT /boot btrfs defaults,subvol=@boot 0 0' "$default_efi_row" >"$fstab"
	bootfs_uuid=
	check_update 1 ''
	grep -Fq 'Unsupported /boot subvolume' "$temp_dir/grub-output" || fail "missing subvolume diagnostic"
	bootfs_uuid=root
	check_update 0 $'update-grub\nentry\norder'
	printf '%s\n' '/dev/disk/by-partuuid/root-partition /boot btrfs subvolid=256 0 0' "$default_efi_row" >"$fstab"
	check_update 1 ''
	grep -Fq 'Unsupported /boot subvolume' "$temp_dir/grub-output" || fail "same-device override ignored subvolid"

	printf '%s\n' 'UUID=root /boot ext4 X-mount.subdir\075/boot 0 0' "$default_efi_row" >"$fstab"
	check_update 1 ''
	grep -Fq 'Unsupported /boot subdirectory selection' "$temp_dir/grub-output" || fail "explicit boot subtree was mounted as a whole filesystem"

	bootfs_uuid=boot
	for retired_spec in UUID=retired /dev/disk/by-id/guest-part2; do
		printf '%s\n' "$retired_spec /boot btrfs subvol=@boot 0 0" "$default_efi_row" >"$fstab"
		check_update 0 $'mount /dev/targetp16\nupdate-grub\nentry\norder'
	done
	# Without the guest alias, the override cannot establish which filesystem
	# owns the requested subvolume.
	printf '%s\n' '/dev/disk/by-id/guest-unresolved /boot btrfs subvol=@boot 0 0' "$default_efi_row" >"$fstab"
	check_update 1 ''
	grep -Fq 'Cannot compare /boot declaration' "$temp_dir/grub-output" || fail "unresolved subvolume was ignored"
	bootfs_uuid=root
	printf '%s\n' '/dev/disk/by-id/guest-unresolved /boot ext4 defaults 0 0' "$default_efi_row" >"$fstab"
	check_update 1 ''
	grep -Fq 'Cannot compare /boot declaration' "$temp_dir/grub-output" || fail "unresolved root override selected the underlay"

	bootfs_uuid=
	rm -- "$fstab"
	efi_dev=/dev/otherp1
	efifs_uuid=esp
	printf '%s\n' stale-root >"$image_root/boot/grub/grub.cfg"
	check_update 0 $'update-grub\nentry\norder'
	assert_eq "root received generated file" generated "$(cat "$image_root/boot/grub/grub.cfg")"
	mv "$image_root/boot/grub" "$temp_dir/legacy-root-grub"
	check_update 0 $'mount /dev/target1\nupdate-grub\nentry\norder'
	mv "$temp_dir/legacy-root-grub" "$image_root/boot/grub"

	printf '%s\n' 'LABEL=BOOT /boot ext4 defaults 0 2' >"$fstab"
	mkdir -p "$image_root/usr/sbin" "$separate_boot/grub2"
	guest_generator=/usr/sbin/grub2-mkconfig
	touch "$image_root/usr/sbin/grub2-mkconfig"
	mv "$separate_boot/grub/grub.cfg" "$separate_boot/grub2/grub.cfg"
	check_update 0 $'mount /dev/targetp16\n/boot/grub2/grub.cfg\nentry\norder'
	# A standard path may lead elsewhere on a root-backed /boot.
	mkdir "$image_root/grub-data"
	touch "$image_root/grub-data/grub.cfg"
	mv "$image_root/boot/grub/grub.cfg" "$temp_dir/boot-underlay.cfg"
	ln -s ../grub-data "$image_root/boot/grub2"
	printf '%s\n' "$default_efi_row" >"$fstab"
	check_update 0 $'/grub-data/grub.cfg\nentry\norder'
	assert_eq "relocated root GRUB2 config" generated "$(cat "$image_root/grub-data/grub.cfg")"
	printf '%s\n' 'LABEL=BOOT /boot ext4 defaults 0 2' >"$fstab"
	mv "$separate_boot/grub2" "$temp_dir/mounted-grub2"
	ln -s ../grub-data "$separate_boot/grub2"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'Unexpected /boot/grub2/grub.cfg target: /grub-data/grub.cfg' "$temp_dir/grub-output" || fail "off-mount GRUB config was accepted"
	rm -- "$separate_boot/grub2"
	mv "$temp_dir/mounted-grub2" "$separate_boot/grub2"
	rm -- "$image_root/boot/grub2" "$image_root/grub-data/grub.cfg"
	rmdir "$image_root/grub-data"
	mv "$temp_dir/boot-underlay.cfg" "$image_root/boot/grub/grub.cfg"
	# The guest's absolute /boot link selects a directory inside the image.
	mv "$image_root/boot" "$image_root/guest-boot"
	ln -s /guest-boot "$image_root/boot"
	expected_boot_mount="$image_root/guest-boot"
	expected_esp_mount="$expected_boot_mount/efi"
	check_update 0 $'mount /dev/targetp16\n/guest-boot/grub2/grub.cfg\nentry\norder'
	assert_eq "linked boot partition received GRUB2 output" generated "$(cat "$separate_boot/grub2/grub.cfg")"
	rm -- "$image_root/boot"
	mv "$image_root/guest-boot" "$image_root/boot"
	expected_boot_mount="$image_root/boot"
	expected_esp_mount="$expected_boot_mount/efi"
	generator_status=8
	check_update 8 $'mount /dev/targetp16\n/boot/grub2/grub.cfg'
	generator_status=0
	touch "$separate_boot/grub/grub.cfg"
	check_update 1 'mount /dev/targetp16'
	ln -s ../boot/grub/grub.cfg "$image_root/etc/grub2.cfg"
	mv "$image_root/etc" "$image_root/image-config"
	ln -s /image-config "$image_root/etc"
	fstab="$image_root/image-config/fstab"
	check_update 0 $'mount /dev/targetp16\n/boot/grub/grub.cfg\nentry\norder'
	rm -- "$image_root/etc"
	mv "$image_root/image-config" "$image_root/etc"
	fstab="$image_root/etc/fstab"
	rm -- "$image_root/etc/grub2.cfg" "$separate_boot/grub/grub.cfg"
	mkdir -p "$separate_boot/efi/EFI/guest"
	forwarding_stub='search --no-floppy --root-dev-only --fs-uuid --set=dev b007-0001
set prefix=($dev)/grub2
export $prefix
configfile $prefix/grub.cfg'
	printf '%s\n' "$forwarding_stub" >"$separate_boot/efi/EFI/guest/grub.cfg"
	rm -- "$separate_boot/grub2/grub.cfg"
	bls_flag=
	ln -s ../boot/grub2/grub.cfg "$image_root/etc/grub2-efi.cfg"
	check_update 0 $'mount /dev/targetp16\n/boot/grub2/grub.cfg\nentry\norder'
	assert_eq "EFI stub preserved" "$forwarding_stub" "$(cat "$separate_boot/efi/EFI/guest/grub.cfg")"
	assert_eq "GRUB2 wrote selected boot config" generated "$(cat "$separate_boot/grub2/grub.cfg")"
	mkdir "$separate_boot/old"
	ln -sfn ../boot/old/grub.cfg "$image_root/etc/grub2-efi.cfg"
	printf '%s\n' active >"$separate_boot/grub2/grub.cfg"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'Ambiguous GRUB configurations' "$temp_dir/grub-output" || fail "dangling EFI link displaced the active config"
	[[ ! -e "$separate_boot/old/grub.cfg" ]] || fail "obsolete EFI link target was created"
	assert_eq "active GRUB2 config preserved" active "$(cat "$separate_boot/grub2/grub.cfg")"
	rm -- "$separate_boot/grub2/grub.cfg"
	mv "$separate_boot/efi/EFI/guest/grub.cfg" "$temp_dir/efi-stub"
	for esp_config in "$forwarding_stub" 'configfile $prefix/grub.cfg' '### BEGIN /etc/grub.d/00_header ###' 'menuentry "Local OS" {'; do
		printf '%s\n' "$esp_config" >"$separate_boot/efi/EFI/guest/grub.cfg"
		check_update 1 'mount /dev/targetp16'
		grep -Fq 'Ambiguous GRUB configurations' "$temp_dir/grub-output" || fail "dangling EFI link displaced the ESP primary"
		[[ ! -e "$separate_boot/old/grub.cfg" ]] || fail "recovery created an unverified forwarding destination"
		grep -Fq 'repair the EFI configuration link and forwarding file' "$temp_dir/grub-output" || fail "missing forwarding repair instructions"
	done
	ln -sfn ../boot/grub2/grub.cfg "$image_root/etc/grub2-efi.cfg"
	printf '%s\n' "${forwarding_stub/b007-0001/b007-0002}" >"$separate_boot/efi/EFI/guest/grub.cfg"
	check_update 1 'mount /dev/targetp16'
	[[ ! -e "$separate_boot/grub2/grub.cfg" ]] || fail "recovery ignored the forwarding device"
	rm -- "$image_root/etc/grub2-efi.cfg" "$separate_boot/efi/EFI/guest/grub.cfg"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'No grub.cfg destination' "$temp_dir/grub-output" || fail "missing GRUB2 destination diagnostic"
	ln -s ../boot/grub2/grub.cfg "$image_root/etc/grub2.cfg"
	touch "$separate_boot/grub/grub.cfg"
	check_update 1 'mount /dev/targetp16'
	[[ ! -s "$separate_boot/grub/grub.cfg" ]] || fail "stale configuration was overwritten"
	rm -- "$separate_boot/grub/grub.cfg"
	check_update 0 $'mount /dev/targetp16\n/boot/grub2/grub.cfg\nentry\norder'
	rm -- "$separate_boot/grub2/grub.cfg"
	mv "$temp_dir/efi-stub" "$separate_boot/efi/EFI/guest/grub.cfg"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'restore the distribution-provided /etc/grub2-efi.cfg link in the image and retry' "$temp_dir/grub-output" ||
		fail "missing recovery instructions for the dangling generic GRUB link"
	assert_eq "EFI stub preserved during recovery" "$forwarding_stub" "$(cat "$separate_boot/efi/EFI/guest/grub.cfg")"
	rm -- "$image_root/etc/grub2.cfg"
	ln -s ../boot/efi/EFI/guest/grub.cfg "$image_root/etc/grub2-efi.cfg"
	check_update 1 'mount /dev/targetp16'
	assert_eq "linked EFI stub preserved" "$forwarding_stub" "$(cat "$separate_boot/efi/EFI/guest/grub.cfg")"
	mv "$separate_boot/efi" "$separate_boot/esp"
	ln -s esp "$separate_boot/efi"
	expected_esp_mount="$image_root/boot/esp"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'Refusing to replace unrecognized EFI GRUB configuration /boot/esp/EFI/guest/grub.cfg' "$temp_dir/grub-output" || fail "did not inspect the forwarding file on the mounted ESP"
	assert_eq "linked ESP forwarding file preserved" "$forwarding_stub" "$(cat "$separate_boot/esp/EFI/guest/grub.cfg")"
	rm -- "$separate_boot/efi"
	mv "$separate_boot/esp" "$image_root/esp"
	ln -s /esp "$separate_boot/efi"
	expected_esp_mount="$image_root/esp"
	efifs_uuid=
	efi_dev=
	printf '%s\n' 'LABEL=BOOT /boot ext4 defaults 0 2' 'UUID=esp /esp vfat' 'LABEL=EFI /boot/./efi vfat' >"$fstab"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'Cannot identify /boot/efi' "$temp_dir/grub-output" || fail "competing ESP mount declarations were accepted"
	printf '%s\n' 'LABEL=BOOT /boot ext4 defaults 0 2' 'UUID=esp /esp vfat' >"$fstab"
	expected_efi_options=defaults
	rm -- "$image_root/etc/grub2-efi.cfg"
	printf '%s\n' '### BEGIN /etc/grub.d/00_header ###' >"$image_root/esp/EFI/guest/grub.cfg"
	mkdir "$image_root/esp/EFI/other"
	printf '%s\n' 'configfile $prefix/grub.cfg' >"$image_root/esp/EFI/other/grub.cfg"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'Ambiguous grub.cfg files' "$temp_dir/grub-output" || fail "competing EFI configurations were ignored"
	rm -- "$image_root/esp/EFI/other/grub.cfg"
	ln -s /esp "$image_root/efi-alias"
	printf '%s\n' 'LABEL=BOOT /boot ext4 defaults 0 2' 'UUID\075esp /efi-alias vfat gid=bootmaint,x-comment=efi\040files' >"$fstab"
	expected_efi_options='gid=bootmaint,x-comment=efi files'
	check_update 0 $'mount /dev/targetp16\n/esp/EFI/guest/grub.cfg\nentry\norder'
	assert_eq "ESP primary config updated" generated "$(cat "$image_root/esp/EFI/guest/grub.cfg")"

	guest_generator=
	rm -- "$image_root/usr/sbin/grub2-mkconfig"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'no supported generator' "$temp_dir/grub-output" || fail "existing GRUB configuration was skipped"
	rm -- "$image_root/esp/EFI/guest/grub.cfg" "$image_root/bin/sh" "$separate_boot/efi"
	mv "$image_root/esp" "$separate_boot/efi"
	expected_esp_mount="$image_root/boot/efi"
	printf '%s\n' 'LABEL=BOOT /boot ext4 defaults 0 2' "$default_efi_row" >"$fstab"
	expected_efi_options=umask=0077
	touch "$image_root/usr/sbin/update-grub"
	ln -s /bin/true "$image_root/usr/sbin/grub2-mkconfig"
	efifs_uuid=
	efi_dev=
	rmdir "$image_root/proc"
	check_update 0 'mount /dev/targetp16'
	grep -Fq 'skipping GRUB and EFI updates' "$temp_dir/grub-output" || fail "missing non-GRUB skip diagnostic"
	mkdir "$image_root/grub-data"
	touch "$image_root/grub-data/grub.cfg"
	rmdir "$separate_boot/grub"
	ln -s /grub-data "$separate_boot/grub"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'no supported generator' "$temp_dir/grub-output" || fail "linked GRUB directory was skipped"
	rm -- "$separate_boot/grub"
	printf '%s\n' 'LABEL=BOOT /boot ext4 defaults 0 2' >"$fstab"
	check_update 1 'mount /dev/targetp16'
	grep -Fq 'Cannot identify /boot/efi' "$temp_dir/grub-output" || fail "missing ESP declaration was skipped"

) || fail "GRUB boot filesystem selection failed"

echo "modify_grub_template: preserves kernel arguments and discards trailing comments"
(
	grub_root="$temp_dir/grub-root"
	mkdir -p "$grub_root/etc/default"
	grub_function=$(declare -f modify_grub_template)
	eval "${grub_function//\/mnt/$grub_root}"
	serial_port=ttyS0
	serial_port_num=0
	grub_marker="$grub_root/substitution-executed"
	while IFS='|' read -r assignment expected_args; do
		grub_file="$grub_root/etc/default/grub"
		printf '%s\n' "$assignment" >"$grub_file"
		bash -n "$grub_file" || fail "GRUB input is not valid shell"
		modify_grub_template
		bash -n "$grub_file" || fail "rewritten [$assignment] is not valid shell"
		assert_eq "rewrite of [$assignment]" \
			"GRUB_CMDLINE_LINUX=\"$expected_args console=tty0 console=ttyS0,115200\"" \
			"$(grep '^GRUB_CMDLINE_LINUX=' "$grub_file")"
	done <<-'CASES'
	GRUB_CMDLINE_LINUX="loglevel=3"|loglevel=3
	export GRUB_CMDLINE_LINUX="loglevel=3"|loglevel=3
	GRUB_CMDLINE_LINUX="loglevel=3" # some comment|loglevel=3
	export GRUB_CMDLINE_LINUX="loglevel=3" # some comment|loglevel=3
	export GRUB_CMDLINE_LINUX="loglevel=3"   |loglevel=3
	export GRUB_CMDLINE_LINUX="some_option=value#suffix" # discard "this" comment|some_option=value#suffix
	GRUB_CMDLINE_LINUX="some_option=\" #suffix\" quiet"|some_option=\" #suffix\" quiet
	export GRUB_CMDLINE_LINUX="some_option=\" #suffix\" quiet" # discard this comment|some_option=\" #suffix\" quiet
	GRUB_CMDLINE_LINUX="some_option=value\\" # discard this comment|some_option=value\\
	GRUB_CMDLINE_LINUX="$(printf " #tag") quiet"|$(printf " #tag") quiet
	export GRUB_CMDLINE_LINUX="$(printf "%s" "$(printf " #tag")") quiet" # discard "this" comment|$(printf "%s" "$(printf " #tag")") quiet
	GRUB_CMDLINE_LINUX="$(printf " #tag"; touch "$grub_marker") quiet" # discard this comment|$(printf " #tag"; touch "$grub_marker") quiet
	CASES
	[ ! -e "$grub_marker" ] || fail "GRUB command substitution was executed"
) || fail "GRUB assignment rewrite failed"

echo "verify_sha: accepts a matching digest for every supported length"
probe_file="$temp_dir/probe.bin"
printf 'probe data\n' >"$probe_file"
file="$probe_file"
for digest_tool in sha1sum sha256sum sha384sum sha512sum; do
	probe_sha=$("$digest_tool" "$probe_file")
	verify_sha "${probe_sha%% *}" >/dev/null 2>&1 ||
		fail "verify_sha rejected a matching $digest_tool digest"
done

echo "verify_sha: mismatching checksum"
if verify_sha "$(printf '%064d' 0)" >/dev/null 2>&1; then
	fail "mismatching sha verification succeeded unexpectedly"
fi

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
			assert_eq "$distro_name $manifest_case checksum line" \
				"$good_digest $marker$image_name" "$image_sha"
			# Match main's argument splitting of the manifest line.
			# shellcheck disable=SC2086
			verify_sha $image_sha >/dev/null 2>&1 || fail "$distro_name image verification failed"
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
if [[ "$entrypoint_output" =~ "Rebooting" ]]; then
	fail "entrypoint attempted reboot after main failed: $entrypoint_output"
fi
if [[ ! "$entrypoint_output" =~ "Imaging failed; reboot suppressed" ]]; then
	fail "entrypoint did not indicate reboot was suppressed: $entrypoint_output"
fi

[[ "$entrypoint_output" != *"unexpected systemctl call:"* ]] || fail "failed imaging invoked systemctl"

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
