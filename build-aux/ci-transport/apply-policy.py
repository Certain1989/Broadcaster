# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0
"""Apply the reviewed opt-in HTTP policy to exact upstream source preimages.

The upstream files retain their original copyright and LGPL notices. No other
source file is changed; the new shared header is CC0. Reject version drift.
"""
import argparse
import hashlib
from pathlib import Path

HERE = Path(__file__).resolve().parent
PINS = {
    'ostree': ('src/libostree/ostree-fetcher-curl.c',
               'f0fc60d21931b24f4e836f813d69b30de8627ba3',
               '9bf79b4e2105c8d1bb7645d21f0d4219840ec50d'),
    'flatpak': ('common/flatpak-utils-http.c',
                '846b66ede7900343ef998df1cc064b4684c56606',
                'f25f11644d837ebee7072e7d0d9bf6b89f6c8939'),
}
INCLUDE = ('#include <curl/curl.h>\n',
           '#include <curl/curl.h>\n#include "broadcaster-ci-http-policy.h"\n')
EDITS = {
    'ostree': [INCLUDE,
        ('static void initiate_next_curl_request (FetcherRequest *req, GTask *task);',
         'static gboolean initiate_next_curl_request (FetcherRequest *req, GTask *task);'),
        ('          initiate_next_curl_request (req, task);\n        }\n      else\n        {',
         '          continued_request = initiate_next_curl_request (req, task);\n        }\n      if (!continued_request)\n        {'),
        ('static void\ninitiate_next_curl_request (FetcherRequest *req, GTask *task)',
         'static gboolean\ninitiate_next_curl_request (FetcherRequest *req, GTask *task)'),
        ('  CURLMcode multi_rc = curl_multi_add_handle (self->multi, req->easy);\n  g_assert (multi_rc == CURLM_OK);\n}',
         '  if (ci_http_policy_active ())\n'
         '    {\n'
         '      g_autofree char *uri = request_get_uri (req, baseuri);\n'
         '      if (ci_http_policy_apply (req->easy, uri, true) != CURLE_OK)\n'
         '        {\n'
         '          g_task_return_new_error (task, G_IO_ERROR, G_IO_ERROR_PERMISSION_DENIED,\n'
         '                                   "CI content transport policy rejected request");\n'
         '          return FALSE;\n'
         '        }\n'
         '    }\n'
         '  CURLMcode multi_rc = curl_multi_add_handle (self->multi, req->easy);\n'
         '  g_assert (multi_rc == CURLM_OK);\n'
         '  return TRUE;\n}'),
        ('  initiate_next_curl_request (req, task);\n\n  g_hash_table_add (self->outstanding_requests, g_steal_pointer (&task));',
         '  if (initiate_next_curl_request (req, task))\n'
         '    g_hash_table_add (self->outstanding_requests, g_steal_pointer (&task));\n'
         '  else if (g_hash_table_size (self->outstanding_requests) == 0)\n'
         '    g_clear_pointer (&self->mainctx, g_main_context_unref);')],
    'flatpak': [INCLUDE,
        ('  res = curl_easy_perform (session->curl);',
         '  if (ci_http_policy_apply (curl, uri, false) != CURLE_OK)\n'
         '    {\n'
         '      curl_easy_setopt (curl, CURLOPT_HTTPHEADER, NULL);\n'
         '      g_set_error_literal (error, G_IO_ERROR, G_IO_ERROR_PERMISSION_DENIED,\n'
         '                           "CI metadata transport policy rejected request");\n'
         '      return FALSE;\n'
         '    }\n'
         '  res = curl_easy_perform (session->curl);'),
        ('  data->status = response;\n\n  if ((data->flags & FLATPAK_HTTP_FLAGS_NOCHECK_STATUS) == 0 &&',
         '  data->status = response;\n\n'
         '  if (ci_http_policy_active () && response >= 300 && response < 400 && response != 304)\n'
         '    {\n'
         '      g_set_error_literal (error, G_IO_ERROR, G_IO_ERROR_PERMISSION_DENIED,\n'
         '                           "CI metadata transport policy rejected redirect");\n'
         '      return FALSE;\n'
         '    }\n'
         '  if ((data->flags & FLATPAK_HTTP_FLAGS_NOCHECK_STATUS) == 0 &&')],
}


def blob(data):
    return hashlib.sha1(b'blob ' + str(len(data)).encode() + b'\0' + data).hexdigest()


def transform(component, original):
    _, before, after = PINS[component]
    if blob(original) != before:
        raise ValueError(f'{component}: unreviewed upstream HTTP source preimage')
    source = original.decode('utf-8')
    for old, new in EDITS[component]:
        if source.count(old) != 1:
            raise ValueError(f'{component}: source anchor not unique')
        source = source.replace(old, new, 1)
    patched = source.encode('utf-8')
    if blob(patched) != after:
        raise ValueError(f'{component}: unexpected HTTP source postimage')
    return patched


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('component', choices=sorted(PINS))
    parser.add_argument('source', type=Path)
    args = parser.parse_args()
    name, before, after = PINS[args.component]
    source = args.source / name
    header = source.with_name('broadcaster-ci-http-policy.h')
    if not source.is_file() or source.is_symlink() or header.exists() or header.is_symlink():
        raise SystemExit('Unexpected source tree or existing CI policy header')
    patched = transform(args.component, source.read_bytes())
    policy = (HERE / 'http-policy.h').read_bytes()
    source.write_bytes(patched)
    header.write_bytes(policy)
    print(f'HTTP_SOURCE_ORACLE: {args.component} {before} -> {after}; policy sha256={hashlib.sha256(policy).hexdigest()}')


if __name__ == '__main__':
    main()
