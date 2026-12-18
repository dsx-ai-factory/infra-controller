#!/usr/bin/env bash
# Regenerate bluefield/otel/ocb-generated/go.mod and go.sum.
#
# Run this whenever otelcol_builder_config_yaml.txt changes (version bump,
# new component, custom module update). After it completes, commit the updated
# files in ocb-generated
#
# Requires: ocb (opentelemetry-collector-builder) on PATH.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if ! command -v ocb &>/dev/null; then
    echo "error: ocb not found. Install opentelemetry-collector-builder" >&2
    exit 1
fi

VERSION=$(cat "$SCRIPT_DIR/otelcol_version.txt")

OCB_VERSION=$(ocb version 2>&1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1)
if [ "$OCB_VERSION" != "$VERSION" ]; then
    echo "error: installed ocb version '$OCB_VERSION' does not match otelcol_version.txt ('$VERSION')" >&2
    echo "       See bluefield/otel/README.md for install instructions." >&2
    exit 1
fi
FILERESOURCE_VERSION=$(bash "$SCRIPT_DIR/get_module_version.sh" "$SCRIPT_DIR/fileresourceprocessor")
TELEMETRYSTATS_VERSION=$(bash "$SCRIPT_DIR/get_module_version.sh" "$SCRIPT_DIR/telemetrystatsprocessor")
PUNTSTATS_VERSION=$(bash "$SCRIPT_DIR/get_module_version.sh" "$SCRIPT_DIR/puntstatsreceiver")

echo "otelcol:              $VERSION"
echo "fileresourceprocessor: $FILERESOURCE_VERSION"
echo "telemetrystatsprocessor: $TELEMETRYSTATS_VERSION"
echo "puntstatsreceiver:    $PUNTSTATS_VERSION"

WORKDIR=$(mktemp -d)
trap 'rm -rf "$WORKDIR"' EXIT

# Custom modules must be siblings of ocb-build/ to match the replace
# directives in the OCB config (../fileresourceprocessor etc.).
cp -r "$SCRIPT_DIR/fileresourceprocessor"   "$WORKDIR/"
cp -r "$SCRIPT_DIR/telemetrystatsprocessor" "$WORKDIR/"
cp -r "$SCRIPT_DIR/puntstatsreceiver"       "$WORKDIR/"

sed \
    -e "s/\${VERSION}/$VERSION/g" \
    -e "s/\${FILERESOURCE_VERSION}/$FILERESOURCE_VERSION/g" \
    -e "s/\${TELEMETRYSTATS_VERSION}/$TELEMETRYSTATS_VERSION/g" \
    -e "s/\${PUNTSTATS_VERSION}/$PUNTSTATS_VERSION/g" \
    "$SCRIPT_DIR/otelcol_builder_config_yaml.txt" > "$WORKDIR/ocb_config.yaml"

cd "$WORKDIR"
ocb --config ocb_config.yaml --skip-compilation

# Select the tested security and instrumentation versions after OCB generation.
# These exact go get requests can raise or lower versions; the check below
# ensures collector component versions stay unchanged.
OTEL_VERSION=v1.48.0
OTEL_LOG_VERSION=v0.24.0

cd ocb-build
COLLECTOR_MODULES_BEFORE=$(go list -m all | grep -E '^(go\.opentelemetry\.io/collector[ /]|github\.com/open-telemetry/opentelemetry-collector-contrib/)')
go get \
    go@1.27.5 \
    github.com/moby/go-archive@v0.3.3 \
    github.com/go-openapi/swag@v0.30.0 \
    github.com/go-openapi/validate@v0.26.1 \
    github.com/klauspost/compress@v1.21.0 \
    go.opentelemetry.io/contrib/bridges/otelzap@v0.21.1 \
    go.opentelemetry.io/contrib/instrumentation/google.golang.org/grpc/otelgrpc@v0.70.0 \
    go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp@v0.70.0 \
    go.opentelemetry.io/otel@${OTEL_VERSION} \
    go.opentelemetry.io/otel/exporters/otlp/otlplog/otlploggrpc@${OTEL_LOG_VERSION} \
    go.opentelemetry.io/otel/exporters/otlp/otlplog/otlploghttp@${OTEL_LOG_VERSION} \
    go.opentelemetry.io/otel/exporters/otlp/otlpmetric/otlpmetricgrpc@${OTEL_VERSION} \
    go.opentelemetry.io/otel/exporters/otlp/otlpmetric/otlpmetrichttp@${OTEL_VERSION} \
    go.opentelemetry.io/otel/exporters/otlp/otlptrace@${OTEL_VERSION} \
    go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracegrpc@${OTEL_VERSION} \
    go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracehttp@${OTEL_VERSION} \
    go.opentelemetry.io/otel/exporters/prometheus@v0.70.0 \
    go.opentelemetry.io/otel/exporters/stdout/stdoutlog@${OTEL_VERSION} \
    go.opentelemetry.io/otel/exporters/stdout/stdoutmetric@${OTEL_VERSION} \
    go.opentelemetry.io/otel/exporters/stdout/stdouttrace@${OTEL_VERSION} \
    go.opentelemetry.io/otel/log@${OTEL_VERSION} \
    go.opentelemetry.io/otel/metric@${OTEL_VERSION} \
    go.opentelemetry.io/otel/sdk@${OTEL_VERSION} \
    go.opentelemetry.io/otel/sdk/log@${OTEL_VERSION} \
    go.opentelemetry.io/otel/sdk/metric@${OTEL_VERSION} \
    go.opentelemetry.io/otel/trace@${OTEL_VERSION} \
    golang.org/x/crypto@v0.61.0 \
    golang.org/x/mod@v0.43.0 \
    golang.org/x/net@v0.65.0 \
    golang.org/x/text@v0.45.0 \
    google.golang.org/grpc@v1.86.0
go mod tidy
COLLECTOR_MODULES_AFTER=$(go list -m all | grep -E '^(go\.opentelemetry\.io/collector[ /]|github\.com/open-telemetry/opentelemetry-collector-contrib/)')
if [ "$COLLECTOR_MODULES_BEFORE" != "$COLLECTOR_MODULES_AFTER" ]; then
    echo "error: security overrides changed collector component versions; revisit them for OCB $VERSION" >&2
    exit 1
fi
cd ..

if ! grep -q "^module otelcol-contrib" ocb-build/go.mod; then
    echo "error: ocb-build/go.mod has unexpected module name:" >&2
    head -3 ocb-build/go.mod >&2
    echo "Expected: module otelcol-contrib" >&2
    exit 1
fi

mkdir -p "$SCRIPT_DIR/ocb-generated"
cp ocb-build/go.mod ocb-build/go.sum "$SCRIPT_DIR/ocb-generated/"

echo ""
echo "Updated:"
echo "  bluefield/otel/ocb-generated/go.mod"
echo "  bluefield/otel/ocb-generated/go.sum"
echo ""
echo "Next steps:"
echo "  1. git add bluefield/otel/ocb-generated/"
echo "  2. git commit -m Updating otelcol-contrib to ${VERSION}"
