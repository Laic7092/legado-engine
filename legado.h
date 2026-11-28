#ifndef LEGADO_ENGINE_H
#define LEGADO_ENGINE_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct LegadoEngine LegadoEngine;

#define LEGADO_CANCELLED "cancelled"

const char *legado_version(void);

LegadoEngine *legado_open(const char *config_json);
void legado_close(LegadoEngine *engine);

void legado_cancel(LegadoEngine *engine);

const char *legado_last_error(const LegadoEngine *engine);

const char *legado_sources(const char *json);

const char *legado_search(LegadoEngine *engine, const char *source_json,
                    const char *key, int32_t page);

const char *legado_explore(LegadoEngine *engine, const char *source_json,
                     const char *url);

const char *legado_explore_page(LegadoEngine *engine, const char *source_json,
                          const char *url, const char *key, int32_t page);

const char *legado_info(LegadoEngine *engine, const char *source_json,
                  const char *book_url);

const char *legado_toc(LegadoEngine *engine, const char *source_json,
                 const char *book_json);

const char *legado_content(LegadoEngine *engine, const char *source_json,
                     const char *book_json, const char *chapter_json);

const char *legado_download(LegadoEngine *engine, const char *source_json,
                      const char *url, const char *dest_path);

const char *legado_cookie_header(LegadoEngine *engine, const char *source_json,
                           const char *url);

const char *legado_set_cookie(LegadoEngine *engine, const char *source_json,
                        const char *url, const char *cookie);

const char *legado_eval(LegadoEngine *engine, const char *source_json,
                  const char *script, const char *input,
                  const char *base_url);

const char *legado_eval_rule(LegadoEngine *engine, const char *source_json,
                       const char *rule, const char *body,
                       const char *base_url);

const char *legado_import(LegadoEngine *engine, const char *text);

const char *legado_replace(const char *rules_json, const char *text,
                      const char *context_json, const char *target);

const char *legado_rss_sources(const char *json);
const char *legado_rss_articles(LegadoEngine *engine, const char *source_json,
                          const char *sort_url);
const char *legado_rss_content(LegadoEngine *engine, const char *source_json,
                         const char *article_json);

#ifdef __cplusplus
}
#endif

#endif
