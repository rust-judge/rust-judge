#!/usr/bin/env bash
# nsk-server 端到端自检：只用 curl + jq，对着任意已运行实例跑。
#
#   ./dev/smoke/curl-tests.sh                          # 默认 http://127.0.0.1:5050
#   ./dev/smoke/curl-tests.sh http://1.2.3.4:5050      # 直连远端（当前部署无鉴权）
#   TOKEN=secret ./dev/smoke/curl-tests.sh https://judge.example.com
#
# 每个用例打印 PASS/FAIL，最后汇总；有失败时退出码 1。
# 依赖：curl、jq（脚本不会在远端装任何东西）。
set -uo pipefail

BASE=${1:-http://127.0.0.1:5050}
TOKEN=${TOKEN:-}
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

command -v curl >/dev/null || { echo "缺少 curl" >&2; exit 2; }
command -v jq >/dev/null || { echo "缺少 jq（brew install jq / dnf install jq）" >&2; exit 2; }

auth=()
[[ -n "$TOKEN" ]] && auth=(-H "Authorization: Bearer $TOKEN")

if [ -t 1 ]; then G=$'\033[32m'; R=$'\033[31m'; B=$'\033[36m'; N=$'\033[0m'; else G=; R=; B=; N=; fi

pass=0
fail=0
ok() { printf '  %sPASS%s %s\n' "$G" "$N" "$1"; pass=$((pass + 1)); }
bad() {
  printf '  %sFAIL%s %s\n' "$R" "$N" "$1"
  fail=$((fail + 1))
}
eq() { # 名称 期望 实际
  if [[ "$2" == "$3" ]]; then ok "$1"; else bad "$1（期望 [$2] 实际 [$3]）"; fi
}
# 桩后端（--backend mock）不执行任何程序，输出类断言只能跳过，不能算失败。
REAL=0
out_eq() {
  if [[ $REAL -eq 1 ]]; then
    eq "$1" "$2" "$3"
  else
    printf '  SKIP %s（mock 后端不执行程序）\n' "$1"
  fi
}
section() { printf '\n%s== %s ==%s\n' "$B" "$1" "$N"; }

# 发请求：method path [json_file] → 设置全局 $code / $body
request() {
  local method=$1 path=$2 file=${3:-}
  # 注意：数组赋值里的 "$method" 必须单独一行——在同一个 local 语句里，
  # bash 会先展开整个命令的变量，再执行赋值，那时 $method 还是空的。
  local out=(-sS -o "$TMP/body" -w '%{http_code}' -X "$method")
  [[ $# -ge 3 ]] && out+=(-H 'content-type: application/json' --data-binary "@$file")
  code=$(curl "${out[@]}" ${auth[@]+"${auth[@]}"} "$BASE$path" 2>"$TMP/err") || code=000
  body=$(cat "$TMP/body" 2>/dev/null || true)
  if [[ "$code" == 000 ]]; then printf '  %s连不上：%s（%s）%s\n' "$R" "$BASE$path" "$(cat "$TMP/err")" "$N"; fi
}

# 断言 /api/run 响应
run_case() { # 名称 json文件
  request POST /api/run "$2"
  if [[ "$code" != 200 ]]; then
    bad "$1（HTTP ${code}：$(jq -c '.error // .' <<<"$body" 2>/dev/null | head -c 300)）"
    return
  fi
  ok "$1（HTTP 200）"
}

printf 'nsk-server 自检  BASE=%s  鉴权=%s\n' "$BASE" "${TOKEN:+Bearer}${TOKEN:-无}"

section "探针与静态信息"
request GET /api/healthz
eq "GET /api/healthz → 200" 200 "$code"
eq "healthz.status=ok" ok "$(jq -r '.status // empty' <<<"$body")"

request GET /api/version
eq "GET /api/version → 200" 200 "$code"
eq "version.service=nsk-server" nsk-server "$(jq -r '.service // empty' <<<"$body")"
if [[ "$(jq -r '(.provider.real_kernel | tostring)' <<<"$body")" == true ]]; then
  REAL=1
  ok "provider.real_kernel=true"
else
  printf '  %s注意%s real_kernel=false：这是桩后端，只验证协议，执行类断言会 SKIP\n' "$R" "$N"
fi

request GET /api/config
eq "GET /api/config → 200" 200 "$code"
printf '  能力矩阵：\n'
jq -r '.capabilities | to_entries[] | "    \(.key) = \(.value)"' <<<"$body" 2>/dev/null || true
if [[ $REAL -eq 1 ]]; then
  eq "isolation.process=available" available "$(jq -r '.capabilities["isolation.process"] // empty' <<<"$body")"
else
  printf '  SKIP isolation.process（mock 后端）\n'
fi
if [[ "$(jq -r '.capabilities["lifecycle.cancel"] // empty' <<<"$body")" == failed ]]; then
  printf '  %s提示%s lifecycle.cancel=failed：进程拿不到可写 cgroup v2 子树，超时/取消会打折扣\n' "$R" "$N"
fi

section "执行：最简 echo"
cat >"$TMP/echo.json" <<'JSON'
{
  "request_id": "smoke-echo",
  "cmd": [{
    "args": ["/bin/echo", "hello"],
    "copy_out": ["stdout", "stderr"],
    "cpu_limit_ns": 1000000000,
    "wall_time_ns": 5000000000,
    "memory_limit_bytes": 268435456,
    "process_limit": 16
  }]
}
JSON
run_case "POST /api/run echo" "$TMP/echo.json"
out_eq "verdict=Accepted" Accepted "$(jq -r '.verdict // empty' <<<"$body")"
out_eq "exit_status=0" 0 "$(jq -r '.exit_status // empty' <<<"$body")"
out_eq "stdout=hello" hello "$(jq -r '.files.stdout // empty' <<<"$body" | tr -d '\r\n')"

section "执行：stdin 透传（/bin/cat）"
cat >"$TMP/cat.json" <<'JSON'
{
  "request_id": "smoke-stdin",
  "cmd": [{
    "args": ["/bin/cat"],
    "stdin": { "content": "3\n" },
    "copy_out": ["stdout"],
    "cpu_limit_ns": 1000000000,
    "wall_time_ns": 5000000000,
    "memory_limit_bytes": 268435456,
    "process_limit": 16
  }]
}
JSON
run_case "POST /api/run cat" "$TMP/cat.json"
out_eq "stdout=3" 3 "$(jq -r '.files.stdout // empty' <<<"$body" | tr -d '\r\n')"

section "执行：copy_in 输入文件"
cat >"$TMP/copyin.json" <<'JSON'
{
  "request_id": "smoke-copyin",
  "cmd": [{
    "args": ["/bin/cat", "in.txt"],
    "copy_in": { "in.txt": { "content": "abc\n" } },
    "copy_out": ["stdout"],
    "cpu_limit_ns": 1000000000,
    "wall_time_ns": 5000000000,
    "memory_limit_bytes": 268435456,
    "process_limit": 16
  }]
}
JSON
run_case "POST /api/run copy_in" "$TMP/copyin.json"
out_eq "stdout=abc" abc "$(jq -r '.files.stdout // empty' <<<"$body" | tr -d '\r\n')"

section "执行：编译 C 程序（考验 /usr 只读挂载 + 工作区可写）"
cat >"$TMP/cc.json" <<'JSON'
{
  "request_id": "smoke-gcc",
  "cmd": [{
    "args": ["/bin/sh", "-c", "gcc -O2 -o a main.c && ./a"],
    "copy_in": { "main.c": { "content": "#include <stdio.h>\nint main(void){printf(\"42\\n\");return 0;}\n" } },
    "copy_out": ["stdout", "stderr"],
    "cpu_limit_ns": 10000000000,
    "wall_time_ns": 20000000000,
    "memory_limit_bytes": 536870912,
    "process_limit": 64
  }]
}
JSON
run_case "POST /api/run gcc" "$TMP/cc.json"
out_eq "stdout=42" 42 "$(jq -r '.files.stdout // empty' <<<"$body" | tr -d '\r\n')"

section "执行：编译 C++ 程序（需要宿主装 gcc-c++ / g++）"
cat >"$TMP/cxx.json" <<'JSON'
{
  "request_id": "smoke-gpp",
  "cmd": [{
    "args": ["/bin/sh", "-c", "g++ -O2 -std=c++17 -o a main.cpp && ./a"],
    "copy_in": { "main.cpp": { "content": "#include <cstdio>\n#include <vector>\nint main(){std::vector<int> v{1,2,3};int s=0;for(int x:v)s+=x;printf(\"%d\\n\",s);return 0;}\n" } },
    "copy_out": ["stdout", "stderr"],
    "cpu_limit_ns": 10000000000,
    "wall_time_ns": 30000000000,
    "memory_limit_bytes": 1073741824,
    "process_limit": 128
  }]
}
JSON
run_case "POST /api/run g++" "$TMP/cxx.json"
cxx_out=$(jq -r '.files.stdout // empty' <<<"$body" | tr -d '\r\n')
cxx_err=$(jq -r '.files.stderr // empty' <<<"$body")
if [[ $REAL -eq 0 ]]; then
  printf '  SKIP stdout=6（mock 后端不执行程序）\n'
elif [[ -z "$cxx_out" && "$cxx_err" == *"not found"* ]]; then
  printf '  SKIP stdout=6（宿主未安装 g++：dnf install -y gcc-c++）\n'
else
  out_eq "stdout=6" 6 "$cxx_out"
fi
if [[ "$code" == 200 && "$(jq -r '.verdict // empty' <<<"$body")" != Accepted ]]; then
  printf '  stderr：%s\n' "$(jq -r '.files.stderr // empty' <<<"$body" | head -c 300)"
fi

section "执行：超时（sleep 5，wall 1s）"
cat >"$TMP/tle.json" <<'JSON'
{
  "request_id": "smoke-tle",
  "cmd": [{
    "args": ["/bin/sleep", "5"],
    "copy_out": ["stdout"],
    "cpu_limit_ns": 1000000000,
    "wall_time_ns": 1000000000,
    "memory_limit_bytes": 268435456,
    "process_limit": 16
  }]
}
JSON
run_case "POST /api/run sleep" "$TMP/tle.json"
out_eq "verdict=Time Limit Exceeded" "Time Limit Exceeded" "$(jq -r '.verdict // empty' <<<"$body")"

section "执行：copy_out_cached + 用 fileId 复用产物"
cat >"$TMP/cached.json" <<'JSON'
{
  "request_id": "smoke-cached",
  "cmd": [{
    "args": ["/bin/sh", "-c", "echo cached > out.txt"],
    "copy_out_cached": ["out.txt"],
    "copy_out": ["stderr"],
    "cpu_limit_ns": 1000000000,
    "wall_time_ns": 5000000000,
    "memory_limit_bytes": 268435456,
    "process_limit": 16
  }]
}
JSON
run_case "POST /api/run copy_out_cached" "$TMP/cached.json"
FID=$(jq -r '.file_ids["out.txt"] // empty' <<<"$body")
if [[ $REAL -eq 0 ]]; then
  printf '  SKIP fileId 复用（mock 后端不会产出文件）\n'
elif [[ -n "$FID" ]]; then
  ok "拿到 out.txt 的 fileId（${FID}）"
  # copy_out_cached 的内容只以 fileId 提供，不再 base64 回传到 files。
  out_eq "cached 内容不回传 files" "" "$(jq -r '.files["out.txt"] // empty' <<<"$body")"
  printf '{"request_id":"smoke-reuse","cmd":[{"args":["/bin/cat","x"],"copy_in":{"x":{"file_id":"%s"}},"copy_out":["stdout"],"cpu_limit_ns":1000000000,"wall_time_ns":5000000000,"memory_limit_bytes":268435456,"process_limit":16}]}' "$FID" >"$TMP/reuse.json"
  run_case "POST /api/run 用 fileId 复用" "$TMP/reuse.json"
  out_eq "stdout=cached" cached "$(jq -r '.files.stdout // empty' <<<"$body" | tr -d '\r\n')"
else
  bad "响应里没有 file_ids.out.txt"
fi

section "文件缓存：上传 → 下载 → 删除"
code=$(curl -sS -o "$TMP/up.json" -w '%{http_code}' -X POST "$BASE/api/file?name=a.out" ${auth[@]+"${auth[@]}"} --data-binary 'compiled')
eq "POST /api/file → 201" 201 "$code"
UP_ID=$(jq -r '.file_id // empty' <"$TMP/up.json")
eq "上传大小=8" 8 "$(jq -r '.size // empty' <"$TMP/up.json")"
if [[ -n "$UP_ID" ]]; then
  got=$(curl -sS ${auth[@]+"${auth[@]}"} "$BASE/api/file/$UP_ID")
  eq "GET /api/file/{id} 内容一致" compiled "$got"
  eq "DELETE /api/file/{id} → 204" 204 "$(curl -sS -o /dev/null -w '%{http_code}' -X DELETE ${auth[@]+"${auth[@]}"} "$BASE/api/file/$UP_ID")"
  eq "删除后 GET → 404" 404 "$(curl -sS -o /dev/null -w '%{http_code}' ${auth[@]+"${auth[@]}"} "$BASE/api/file/$UP_ID")"
else
  bad "上传没拿到 file_id"
fi

section "跨域：浏览器预检（页面 → API）"
# 页面在 http://host、API 在 http://host:5050 时，浏览器认定跨域；预检不过，
# 页面上只会看到 "Failed to fetch"，与实际执行能力无关。
# ORIGIN=none 表示同源反代部署（浏览器不跨域），显式跳过本项。
if [[ "${ORIGIN:-}" == "none" ]]; then
  printf '  SKIP 由 ORIGIN=none 跳过（同源反代部署）\n'
else
  cors_origin=${ORIGIN:-http://$(printf '%s' "$BASE" | sed -E 's#^https?://##; s#:[0-9]+$##')}
  code=$(curl -sS -o /dev/null -D "$TMP/cors.h" -w '%{http_code}' -X OPTIONS "$BASE/api/run" \
    -H "Origin: $cors_origin" \
    -H 'access-control-request-method: POST' \
    -H 'access-control-request-headers: content-type' 2>/dev/null) || code=000
  acao=$(tr -d '\r' <"$TMP/cors.h" 2>/dev/null | awk 'tolower($1) == "access-control-allow-origin:" {print $2}')
  eq "OPTIONS /api/run 预检 → 200（来源 ${cors_origin}）" 200 "$code"
  if [[ -n "$acao" ]]; then
    ok "响应带 Access-Control-Allow-Origin: $acao"
  else
    bad "没有 Access-Control-Allow-Origin：浏览器会丢弃响应，页面表现为连不上（检查 NSK_CORS_ORIGINS）"
  fi
fi

section "错误路径"
printf '{"cmd":[{"args":["/bin/echo"]}' >"$TMP/bad.json"
request POST /api/run "$TMP/bad.json"
eq "非法 JSON → 400" 400 "$code"
code=$(curl -sS -o /dev/null -w '%{http_code}' ${auth[@]+"${auth[@]}"} "$BASE/api/nope")
eq "未知路径 → 404" 404 "$code"
code=$(curl -sS -o /dev/null -w '%{http_code}' -X POST ${auth[@]+"${auth[@]}"} "$BASE/api/file")
eq "空上传 → 400" 400 "$code"
printf '{"cmd":[{"args":["/bin/echo"],"unknown_field":1}]}' >"$TMP/unknown.json"
request POST /api/run "$TMP/unknown.json"
eq "未知字段 → 400" 400 "$code"

printf '\n%s结果：%d 通过，%d 失败%s\n' "$([[ $fail -eq 0 ]] && echo "$G" || echo "$R")" "$pass" "$fail" "$N"
[[ $fail -eq 0 ]] || exit 1
