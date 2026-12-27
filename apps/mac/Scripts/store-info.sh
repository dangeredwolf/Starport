#!/bin/sh
# Share document types, URL schemes and usage descriptions with the direct build.
set -eu
cp "$SCRIPT_INPUT_FILE_0" "$SCRIPT_OUTPUT_FILE_0"
for key in SUEnableAutomaticChecks SUFeedURL SUPublicEDKey SURequireFeedBundleIdentifier SURequireSignedFeed SUVerifyUpdateBeforeExtraction; do
    plutil -remove "$key" "$SCRIPT_OUTPUT_FILE_0"
done
