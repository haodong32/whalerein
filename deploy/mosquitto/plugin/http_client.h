#ifndef WHALEREIN_HTTP_CLIENT_H
#define WHALEREIN_HTTP_CLIENT_H

#include <stdbool.h>
#include <stddef.h>

#define AUTH_BODY_MAX 65536
#define AUTH_RESPONSE_MAX 262144
#define AUTH_REQUEST_MAX (AUTH_BODY_MAX + 1024)

struct auth_buffers {
	char body[AUTH_BODY_MAX];
	char request[AUTH_REQUEST_MAX];
	char response[AUTH_RESPONSE_MAX];
};

bool form_append(char *body, size_t capacity, size_t *used, const char *label, const char *value);
int http_post(const char *url, const char *token, const char *body,
	      struct auth_buffers *buffers, int timeout_ms);

#endif
