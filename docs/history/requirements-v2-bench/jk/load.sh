#!/bin/sh
ls bulk/*.ndjson | xargs -P 8 -I{} sh -c 'curl -s -o /dev/null -w "%{http_code}\n" -XPOST 127.0.0.1:19200/ev/_bulk -H "content-type: application/x-ndjson" --data-binary @{}' | sort | uniq -c
