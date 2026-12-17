# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0
"""Exercise the shared native policy with benign loopback TLS/HTTP servers."""
import http.server
import os
import pathlib
import shlex
import ssl
import subprocess
import tempfile
import threading

HERE = pathlib.Path(__file__).resolve().parent
DRIVER = r'''
#include "http-policy.h"
#include <stdio.h>
static size_t discard(char *p, size_t n, size_t m, void *u) {
  (void)p; (void)u; return n*m;
}
int main(int argc, char **argv) {
  if (argc != 3) return 2;
  CURL *c = curl_easy_init();
  if (!c) return 2;
  curl_easy_setopt(c, CURLOPT_URL, argv[2]);
  curl_easy_setopt(c, CURLOPT_FOLLOWLOCATION, 1L);
  curl_easy_setopt(c, CURLOPT_TIMEOUT, 5L);
  curl_easy_setopt(c, CURLOPT_WRITEFUNCTION, discard);
  CURLcode code = ci_http_policy_apply(c, argv[2], strcmp(argv[1], "content") == 0);
  if (code != CURLE_OK) { curl_easy_cleanup(c); return 78; }
  code = curl_easy_perform(c);
  long status = 0;
  curl_easy_getinfo(c, CURLINFO_RESPONSE_CODE, &status);
  curl_easy_cleanup(c);
  printf("curl=%d status=%ld\n", code, status);
  return code == CURLE_OK && status == 200 ? 0 : 1;
}
'''


def main():
    with tempfile.TemporaryDirectory(prefix='ci-http-policy-') as name:
        work = pathlib.Path(name)
        (work / 'driver.c').write_text(DRIVER)
        flags = shlex.split(subprocess.check_output(['pkg-config', '--cflags', '--libs', 'libcurl'], text=True, timeout=10))
        exe = work / 'driver'
        subprocess.run(['cc', '-std=c11', '-Wall', '-Wextra', '-Werror', '-I', str(HERE), str(work / 'driver.c'), '-o', str(exe), *flags], check=True, timeout=60)
        key, cert = work / 'key.pem', work / 'cert.pem'
        subprocess.run(['openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                        '-subj', '/CN=CI loopback fixture', '-addext', 'subjectAltName=IP:127.0.0.1',
                        '-keyout', str(key), '-out', str(cert)], check=True, capture_output=True, timeout=20)
        seen = []
        redirects = {}

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                seen.append((self.server.server_port, self.path))
                if self.path in redirects:
                    self.send_response(302)
                    self.send_header('Location', redirects[self.path])
                    self.send_header('Content-Length', '0')
                    self.end_headers()
                else:
                    self.send_response(200)
                    self.send_header('Content-Length', str(len(b'benign fixture')))
                    self.end_headers()
                    self.wfile.write(b'benign fixture')

            def log_message(self, *_):
                pass

        servers = [http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler) for _ in range(3)]
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        for server in servers[:2]:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        threads = [threading.Thread(target=s.serve_forever, daemon=True) for s in servers]
        for thread in threads:
            thread.start()
        try:
            base = f'https://127.0.0.1:{servers[0].server_port}'
            primary, mirror = base + '/primary/', base + '/mirror/'
            env = dict(os.environ, FLATPAK_CI_REMOTE_URL=primary,
                       FLATPAK_CI_CONTENT_FALLBACK=mirror, FLATPAK_CI_FIXTURE_CA=str(cert))
            oid = 'objects/ab/' + 'c' * 62

            def run(kind, uri, result, custom=None):
                p = subprocess.run([str(exe), kind, uri], env=custom or env, capture_output=True,
                                   text=True, timeout=10)
                assert p.returncode == result, (kind, uri, result, p.returncode, p.stdout, p.stderr)
                return p.stdout

            selected = oid + '.filez'
            retry = dict(env, FLATPAK_CI_RETRY_OBJECT=selected)
            env.pop('FLATPAK_CI_RETRY_OBJECT', None)
            run('metadata', primary + 'summary.idx', 0)
            run('content', primary + selected, 0)
            run('content', primary + selected, 0, retry)
            run('metadata', primary + selected, 0, retry)
            other = 'objects/de/' + 'f' * 62 + '.filez'
            run('content', primary + other, 0, retry)
            for suffix in ('.commit', '.dirtree', '.dirmeta', '.commitmeta'):
                run('content', primary + oid + suffix, 0, retry)
            assert [path for _, path in seen] == [
                '/primary/summary.idx', '/primary/' + selected, '/mirror/' + selected,
                '/primary/' + selected, '/primary/' + other,
                *('/primary/' + oid + s for s in ('.commit', '.dirtree', '.dirmeta', '.commitmeta'))]
            count = len(seen)
            for kind, uri in [('content', mirror + selected),
                              ('content', mirror + other),
                              ('metadata', mirror + selected),
                              ('metadata', mirror + oid + '.commit'),
                              ('content', mirror + oid + '.commitmeta'),
                              ('content', mirror + 'summary.idx'),
                              ('content', primary + '../outside'),
                              ('content', primary + '%2e%2e/outside'),
                              ('content', primary + '/outside'),
                              ('content', primary + 'summary.idx?x=1'),
                              ('content', base + '/unapproved/object'),
                              ('content', f'https://127.0.0.1:{servers[1].server_port}/primary/summary.idx')]:
                run(kind, uri, 78, retry)
            for invalid in ('', oid + '.commit', oid.upper() + '.filez', selected + '?q=1',
                            mirror + selected, '../' + selected):
                run('content', primary + selected, 78, dict(env, FLATPAK_CI_RETRY_OBJECT=invalid))
            assert len(seen) == count, seen
            print('HTTP_POLICY_ORACLE: only selected ordinary filez routed; other content and metadata primary; direct alternate and malformed selectors denied')
            for i, target in enumerate([f'http://127.0.0.1:{servers[2].server_port}/target',
                                        f'https://127.0.0.1:{servers[1].server_port}/target',
                                        primary + 'target']):
                path = f'/primary/redirect-{i}'
                redirects[path] = target
                count = len(seen)
                assert 'status=302' in run('metadata', base + path, 1)
                assert seen[count:] == [(servers[0].server_port, path)]
                mirror_path = '/mirror/' + selected
                redirects[mirror_path] = target
                count = len(seen)
                assert 'status=302' in run('content', primary + selected, 1, retry)
                assert seen[count:] == [(servers[0].server_port, mirror_path)]
                del redirects[mirror_path]
            print('HTTP_POLICY_ORACLE: TLS positive; downgrade, cross-destination and same-destination redirects not followed')
            no_ca = dict(env, FLATPAK_CI_FIXTURE_CA=str(work / 'absent.pem'))
            count = len(seen)
            run('metadata', primary + 'summary.idx', 1, no_ca)
            assert len(seen) == count
            prod = dict(env, FLATPAK_CI_REMOTE_URL='https://dl.flathub.org/repo/',
                        FLATPAK_CI_CONTENT_FALLBACK='https://mirrors.ustc.edu.cn/flathub/')
            run('metadata', 'https://dl.flathub.org/repo/summary.idx', 78, prod)
            print('HTTP_POLICY_ORACLE: fixture trust cannot be applied to production; TLS verification required')
            # Unset opt-in preserves normal libcurl behavior (benign local route).
            inactive = dict(env)
            del inactive['FLATPAK_CI_CONTENT_FALLBACK']
            inactive.pop('FLATPAK_CI_FIXTURE_CA')
            run('metadata', f'http://127.0.0.1:{servers[2].server_port}/target', 0, inactive)
            print('HTTP_POLICY_ORACLE: inactive path unchanged')
        finally:
            for server in servers:
                server.shutdown()
                server.server_close()
            for thread in threads:
                thread.join(timeout=3)


if __name__ == '__main__':
    main()
