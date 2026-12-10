#!/usr/bin/env bash
set -eo pipefail

record_build() {
    if [[ -n ${CRAFT_CACHE_UNITS:-} ]]; then
        "$@" |
            awk 'index($0, "{\"reason\":") == 1 { print >> ENVIRON["CRAFT_CACHE_UNITS"]; next } { print }'
    else
        "$@"
    fi
}

targets=(--workspace --locked --lib --bins --tests)
nextest=()
doctests=(--workspace --locked --doc)
case ${GATE_TESTS:-all} in
    all) ;;
    none)
        echo "No workspace tests are affected."
        exit 0
        ;;
    some)
        nextest+=(-E "${GATE_TEST_FILTER:?Missing affected nextest filter}")
        read -r -a unaffected <<< "${GATE_TEST_SKIP:?Missing unaffected workspace members}"
        for member in "${unaffected[@]}"; do
            doctests+=(--exclude "$member")
        done
        ;;
    *)
        echo "::error::Unknown test selection: $GATE_TESTS"
        exit 1
        ;;
esac

if [[ -n ${NEXTEST_PARTITION:-} ]]; then
    nextest+=(--partition "$NEXTEST_PARTITION")
fi
if [[ ${GATE_TESTS:-all} == some ]]; then
    nextest+=(--no-tests=pass)
fi

cargo_format=()
nextest_format=()
if [[ -n ${CRAFT_CACHE_UNITS:-} ]]; then
    cargo_format=(--message-format json-render-diagnostics)
    nextest_format=(--cargo-message-format json-render-diagnostics)
fi

test_status=0
record_build cargo nextest run "${nextest_format[@]}" "${targets[@]}" --no-fail-fast "${nextest[@]}" ||
    test_status=$?

# Shard 1 also saves the workspace cache on main. Record the doctest libraries there.
if [[ ${GATE_SHARD:-1} == 1 ]]; then
    if [[ ${GATE_TESTS:-all} == all || " ${GATE_TEST_SKIP:-} " != *" filmcraft-ui-egui "* ]]; then
        record_build cargo test "${cargo_format[@]}" "${targets[@]}" -- \
            --exact i18n::tests::missing_translations_report --nocapture ||
            echo "::warning::The translation report could not be printed."
    fi
    if (( test_status == 0 )); then
        record_build cargo test "${cargo_format[@]}" "${doctests[@]}"
    fi
fi
exit "$test_status"
