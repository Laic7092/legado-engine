/* A host-shaped smoke test: every returned string is owned and freed, the
 * error code tells failures apart, and a cancellation scope leaves the engine
 * usable. */
#include <stdio.h>
#include <string.h>
#include "legado.h"

int main(void) {
    char *version = legado_version();
    printf("%s\n", version);
    legado_free(version);

    LegadoEngine *engine = legado_open("{\"direct\":true}");
    if (!engine) {
        char *why = legado_last_error(NULL);
        fprintf(stderr, "open failed: %s\n", why);
        legado_free(why);
        return 1;
    }

    char *error = legado_last_error(engine);
    if (strlen(error) != 0) {
        fprintf(stderr, "unexpected error: %s\n", error);
        legado_free(error);
        return 1;
    }
    legado_free(error);

    char *answer = legado_search(engine,
        "{\"bookSourceName\":\"x\",\"bookSourceUrl\":\"https://example.com\"}",
        "k", 1);
    if (answer) {
        fprintf(stderr, "expected a missing searchUrl error, got %s\n", answer);
        legado_free(answer);
        return 1;
    }
    char *code = legado_last_error_code(engine);
    char *why = legado_last_error(engine);
    printf("expected error: [%s] %s\n", code, why);
    if (strcmp(code, "config") != 0) {
        fprintf(stderr, "a missing searchUrl should be a config error, not %s\n", code);
        return 1;
    }
    legado_free(code);
    legado_free(why);

    char *imported = legado_import(
        NULL,
        "[{\"bookSourceUrl\":\"https://a.test\"},"
        "{\"sourceUrl\":\"https://b.test\"}]");
    if (!imported || !strstr(imported, "\"bookSources\"") ||
        !strstr(imported, "\"rssSources\"")) {
        fprintf(stderr, "legado_import failed\n");
        return 1;
    }
    printf("import: %s\n", imported);
    legado_free(imported);

    char *cleaned = legado_replace(
        "[{\"id\":1,\"name\":\"ad\",\"pattern\":\"(本章完)\",\"replacement\":\"\"}]",
        "正文(本章完)", NULL, NULL);
    if (!cleaned || !strstr(cleaned, "\"text\":\"正文\"")) {
        fprintf(stderr, "legado_replace failed\n");
        return 1;
    }
    printf("replace: %s\n", cleaned);
    legado_free(cleaned);

    char *inline_link = legado_import(
        NULL, "legado://import/bookSource?src=eyJib29rU291cmNlVXJsIjoiaHR0cHM6Ly9hLnRlc3QifQ==");
    if (!inline_link || !strstr(inline_link, "\"origin\":\"base64\"")) {
        fprintf(stderr, "inline import failed\n");
        return 1;
    }
    legado_free(inline_link);

    char *checked = legado_validate_source(
        "[{\"bookSourceUrl\":\"https://a.test\",\"bookSourceType\":1}]");
    if (!checked || !strstr(checked, "\"supported\":false")) {
        fprintf(stderr, "an audio source should be reported as unsupported\n");
        return 1;
    }
    printf("validate: %s\n", checked);
    legado_free(checked);

    char *cover = legado_cover(engine, "{\"bookSourceUrl\":\"https://a.test\"}",
                               "https://cdn.test/a.jpg");
    if (!cover || strcmp(cover, "https://cdn.test/a.jpg") != 0) {
        fprintf(stderr, "a cover without coverDecodeJs must pass through\n");
        return 1;
    }
    legado_free(cover);

    size_t image_len = 12345;
    uint8_t *image = legado_image(engine, "{\"bookSourceUrl\":\"https://a.test\"}",
                                 "https://cdn.test/a.jpg", NULL, &image_len);
    if (image || image_len != 0) {
        fprintf(stderr, "a failed image must report a zero length\n");
        return 1;
    }

    LegadoCancel *scope = legado_cancel_scope_new(engine);
    legado_cancel_scope_cancel(scope);
    legado_cancel_scope_free(scope);
    legado_cancel(engine);
    legado_cancel(NULL);

    char *after_cancel = legado_replace(
        "[{\"id\":1,\"name\":\"ad\",\"pattern\":\"123\",\"replacement\":\"\"}]",
        "共 123 章", NULL, NULL);
    if (!after_cancel || !strstr(after_cancel, "\"text\":\"共  章\"")) {
        fprintf(stderr, "a cancel on an idle handle broke the next call\n");
        return 1;
    }
    legado_free(after_cancel);

    legado_close(engine);
    printf("ok\n");
    return 0;
}
