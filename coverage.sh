#!/bin/bash
# HTML coverage report in target/llvm-cov/html; needs cargo-llvm-cov (cargo install cargo-llvm-cov)
exec cargo llvm-cov --html "$@"
