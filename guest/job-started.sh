#!/bin/sh
# GitHub runner hook: tells the host a job began, so its time limit starts.
run_id=$(printf '%s' "${GITHUB_RUN_ID:-}" | tr -cd '0-9')
printf '\n@@mvos {"event":"job-started","run_id":"%s"}\n' "$run_id" > /dev/console
