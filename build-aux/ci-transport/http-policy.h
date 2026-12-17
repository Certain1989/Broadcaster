/* SPDX-FileCopyrightText: 2026 Broadcaster contributors
 * SPDX-License-Identifier: CC0-1.0
 * CI-only opt-in policy for the two native HTTP clients. */
#ifndef BROADCASTER_CI_HTTP_POLICY_H
#define BROADCASTER_CI_HTTP_POLICY_H
#include <curl/curl.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static inline bool
ci_http_policy_active (void)
{
  return getenv ("FLATPAK_CI_CONTENT_FALLBACK") != NULL;
}

static inline bool
ci_http_hex (char c)
{
  return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f');
}

/* No URL normalization can turn these literal path segments into a different
 * authority or escape the approved path. No percent escapes, dot segments,
 * query, fragment, userinfo, or backslash are admitted. */
static inline bool
ci_http_safe_path (const char *path)
{
  const char *segment = path;
  if (!*path)
    return false;
  for (const char *p = path; ; p++)
    {
      if (*p == '/' || *p == '\0')
        {
          size_t n = (size_t)(p - segment);
          if (n == 0 || (n == 1 && segment[0] == '.')
              || (n == 2 && segment[0] == '.' && segment[1] == '.'))
            return false;
          if (*p == '\0')
            return true;
          segment = p + 1;
        }
      else if (!((*p >= 'a' && *p <= 'z') || (*p >= 'A' && *p <= 'Z')
                 || (*p >= '0' && *p <= '9') || *p == '.' || *p == '-' || *p == '_'))
        return false;
    }
}

static inline bool
ci_http_filez_path (const char *path)
{
  if (strncmp (path, "objects/", 8) != 0 || strlen (path) != 8 + 2 + 1 + 62 + 6)
    return false;
  path += 8;
  if (!ci_http_hex (path[0]) || !ci_http_hex (path[1]) || path[2] != '/')
    return false;
  path += 3;
  for (size_t i = 0; i < 62; i++)
    if (!ci_http_hex (path[i]))
      return false;
  path += 62;
  return strcmp (path, ".filez") == 0;
}

/* The sole exception to the production endpoint pair is a same-port literal
 * loopback fixture pair. TLS fixtures use an explicit local certificate only. */
static inline bool
ci_http_fixture_pair (const char *primary, const char *alternate, bool *tls)
{
  const char *port;
  if (strncmp (primary, "https://127.0.0.1:", 18) == 0)
    { *tls = true; port = primary + 18; }
  else if (strncmp (primary, "http://127.0.0.1:", 17) == 0)
    { *tls = false; port = primary + 17; }
  else
    return false;
  const char *end = port;
  unsigned int value = 0;
  while (*end >= '0' && *end <= '9' && end - port < 5)
    { value = value * 10 + (unsigned int)(*end - '0'); end++; }
  if (end == port || *port == '0' || value > 65535 || strcmp (end, "/primary/") != 0)
    return false;
  size_t n = (size_t)(end - primary);
  return strncmp (alternate, primary, n) == 0 && strcmp (alternate + n, "/mirror/") == 0;
}

static inline bool
ci_http_allowed (const char *uri, bool *tls, const char **ca)
{
  const char *primary = getenv ("FLATPAK_CI_REMOTE_URL");
  const char *alternate = getenv ("FLATPAK_CI_CONTENT_FALLBACK");
  const char *selected = getenv ("FLATPAK_CI_RETRY_OBJECT");
  *ca = getenv ("FLATPAK_CI_FIXTURE_CA");
  if (!primary || !alternate || !uri || (selected && !ci_http_filez_path (selected)))
    return false;
  if (strcmp (primary, "https://dl.flathub.org/repo/") == 0
      && strcmp (alternate, "https://mirrors.ustc.edu.cn/flathub/") == 0)
    {
      *tls = true;
      if (*ca != NULL)
        return false;
    }
  else if (!ci_http_fixture_pair (primary, alternate, tls)
           || (*tls && (!*ca || !**ca)) || (!*tls && *ca))
    return false;
  /* Native callers must always supply a primary URL. Even a direct URL
   * for the selected alternate object is refused. */
  size_t n = strlen (primary);
  return strncmp (uri, primary, n) == 0 && ci_http_safe_path (uri + n);
}

static inline CURLcode
ci_http_policy_apply (CURL *curl, const char *uri, bool allow_content)
{
  if (!ci_http_policy_active ())
    return CURLE_OK;
  bool tls = false;
  const char *ca = NULL;
  if (!ci_http_allowed (uri, &tls, &ca))
    return CURLE_URL_MALFORMAT;
#define CI_HTTP_SET(option, value) do { \
    CURLcode code = curl_easy_setopt (curl, option, value); \
    if (code != CURLE_OK) return code; \
  } while (0)
  CI_HTTP_SET (CURLOPT_FOLLOWLOCATION, 0L);
  CI_HTTP_SET (CURLOPT_PROTOCOLS_STR, tls ? "https" : "http");
  CI_HTTP_SET (CURLOPT_REDIR_PROTOCOLS_STR, tls ? "https" : "http");
  CI_HTTP_SET (CURLOPT_PROXY, "");
  CI_HTTP_SET (CURLOPT_SSL_VERIFYPEER, 1L);
  CI_HTTP_SET (CURLOPT_SSL_VERIFYHOST, 2L);
  if (ca)
    CI_HTTP_SET (CURLOPT_CAINFO, ca);
  /* The Python transaction derives this selector from a typed primary 404
   * and enables it only after the fresh signed plan is confirmed. No
   * alternate contenturl is configured. The metadata client never routes. */
  const char *selected = getenv ("FLATPAK_CI_RETRY_OBJECT");
  const char *primary = getenv ("FLATPAK_CI_REMOTE_URL");
  if (allow_content && selected && strcmp (uri + strlen (primary), selected) == 0)
    {
      char target[256];
      int n = snprintf (target, sizeof target, "%s%s", getenv ("FLATPAK_CI_CONTENT_FALLBACK"), selected);
      if (n < 0 || (size_t)n >= sizeof target)
        return CURLE_URL_MALFORMAT;
      /* libcurl copies CURLOPT_URL. Its effective URL is the actual cache
       * endpoint, including in the native error path. */
      CI_HTTP_SET (CURLOPT_URL, target);
      fprintf (stderr, "CONTENT_OBJECT_ROUTE: %s\n", selected);
    }
#undef CI_HTTP_SET
  return CURLE_OK;
}
#endif
