#ifndef LEGADO_ENGINE_H
#define LEGADO_ENGINE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct LegadoEngine LegadoEngine;
/* A cancellation scope for one call (see below). */
typedef struct LegadoCancel LegadoCancel;

#define LEGADO_CANCELLED "cancelled"

/* ---- memory ---------------------------------------------------------------
 * Every non-NULL char* returned by this library is a copy the caller owns.
 * Release it with legado_free(), even legado_version() and legado_last_error().
 * Byte buffers from legado_image() go through legado_free_bytes(). A NULL
 * return means the call failed; ask legado_last_error()/legado_last_error_code().
 * Passing NULL to either free function is a no-op.
 */
void legado_free(char *text);
void legado_free_bytes(uint8_t *data, size_t len);

char *legado_version(void);

LegadoEngine *legado_open(const char *config_json);
void legado_close(LegadoEngine *engine);

/* Stops every call in flight on the engine. The next call starts clean. */
void legado_cancel(LegadoEngine *engine);

/* Binds a fresh token to the calling thread. Calls started on that thread until
 * legado_cancel_scope_free() also watch it, so
 *   LegadoCancel *scope = legado_cancel_scope_new(engine);
 *   ... legado_cancel_scope_cancel(scope) from another thread ...
 * stops exactly those calls and leaves the rest of the engine running.
 * Create and free it on the thread that runs the calls; cancel it from anywhere.
 * legado_cancel() stops them too, and never poisons the engine. */
LegadoCancel *legado_cancel_scope_new(LegadoEngine *engine);
void legado_cancel_scope_cancel(LegadoCancel *scope);
void legado_cancel_scope_free(LegadoCancel *scope);

/* The last failure on this thread, empty after a successful call. */
char *legado_last_error(const LegadoEngine *engine);

/* "cancelled", "timeout", "network", "http_status", "rule", "login",
 * "config", "browser_required", "unsupported", "internal", or "" after a
 * successful call. When "browser_required" or "login" is returned, call
 * legado_take_browser_requests() on the same thread for the request details. */
char *legado_last_error_code(const LegadoEngine *engine);

/* One summary per source, including `exploreScreen` (the discover filter panel). */
char *legado_sources(const char *json);

/* [{"supported": bool, "issues": [...], "warnings": [...]}, ...] — one entry
 * per source, telling the host up front what this engine will ignore. */
char *legado_validate_source(const char *json);

char *legado_search(LegadoEngine *engine, const char *source_json,
                    const char *key, int32_t page);

char *legado_explore(LegadoEngine *engine, const char *source_json,
                     const char *url);

char *legado_explore_page(LegadoEngine *engine, const char *source_json,
                          const char *url, const char *key, int32_t page);

char *legado_info(LegadoEngine *engine, const char *source_json,
                  const char *book_url);

char *legado_toc(LegadoEngine *engine, const char *source_json,
                 const char *book_json);

char *legado_content(LegadoEngine *engine, const char *source_json,
                     const char *book_json, const char *chapter_json);

/* {"chapters": [...], "truncated": bool, "warnings": [...]} */
char *legado_toc_ex(LegadoEngine *engine, const char *source_json,
                    const char *book_json);

/* {"text": ..., "title": ..., "images": [...], "nextUrl": ...,
 *  "truncated": bool, "warnings": [...]}
 * `images` is filled for comic sources (bookSourceType 2); `legado_content`
 * returns those urls joined by newlines. */
char *legado_content_ex(LegadoEngine *engine, const char *source_json,
                        const char *book_json, const char *chapter_json);

/* {"logs": [...], "login": {values, refresh, reset, login, exploreRefresh},
 *  "explore": [{"kind": ..., "value": ...}], "warnings": [...]}
 * Taking the events clears them; read them on the thread that ran the call. */
char *legado_take_events(LegadoEngine *engine);

/* coverDecodeJs applied to a cover URL: the URL an image loader can use. */
char *legado_cover(LegadoEngine *engine, const char *source_json,
                   const char *cover_url);

/* The image bytes, fetched with the source's headers, cookies and proxy.
 * `referer` may be NULL. `out_len` receives the length (0 on failure); release
 * the buffer with legado_free_bytes(ptr, len). */
uint8_t *legado_image(LegadoEngine *engine, const char *source_json,
                      const char *url, const char *referer, size_t *out_len);

/* HttpTts JSON + text -> {"url", "method", "headers", "body", "charset"}.
 * The host fetches the URL and plays the audio. `speed` is speakSpeed (5). */
char *legado_tts_request(LegadoEngine *engine, const char *tts_json,
                         const char *text, int32_t speed);

char *legado_download(LegadoEngine *engine, const char *source_json,
                      const char *url, const char *dest_path);

char *legado_cookie_header(LegadoEngine *engine, const char *source_json,
                           const char *url);

char *legado_set_cookie(LegadoEngine *engine, const char *source_json,
                        const char *url, const char *cookie);

/* Browser requests made by this thread (also those behind a browser_required
 * failure): a JSON array of {url, method, headers, body, webJs, delayMs,
 * reason, awaitResult}. Taking them clears the queue. */
char *legado_take_browser_requests(void);

/* Consumes a WebView capture: {"requestUrl", "finalUrl", "body", "status",
 * "headers", "cookies":[{name,value,domain,path,secure,httpOnly}]}. Cookies
 * enter the source jar; the body answers the next retry of requestUrl; browser
 * await calls continue. */
char *legado_webview_result(LegadoEngine *engine, const char *source_json,
                            const char *result_json);

/* The source's stored cookies as a JSON array (same Cookie shape). */
char *legado_cookies(LegadoEngine *engine, const char *source_json);
char *legado_clear_cookies(LegadoEngine *engine, const char *source_json);

char *legado_eval(LegadoEngine *engine, const char *source_json,
                  const char *script, const char *input,
                  const char *base_url);

char *legado_eval_rule(LegadoEngine *engine, const char *source_json,
                       const char *rule, const char *body,
                       const char *base_url);

char *legado_import(LegadoEngine *engine, const char *text);

char *legado_replace(const char *rules_json, const char *text,
                     const char *context_json, const char *target);

char *legado_rss_sources(const char *json);
char *legado_rss_articles(LegadoEngine *engine, const char *source_json,
                          const char *sort_url);
char *legado_rss_content(LegadoEngine *engine, const char *source_json,
                         const char *article_json);

#ifdef __cplusplus
}
#endif

#endif
