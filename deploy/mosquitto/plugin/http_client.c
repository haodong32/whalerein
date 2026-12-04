#include "http_client.h"

#include <netdb.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

int http_post(const char *url, const char *token, const char *body,
		     struct auth_buffers *buffers, int timeout_ms)
{
	char *request = buffers->request;
	char *response = buffers->response;
	const size_t response_len = sizeof(buffers->response);
	char host[256] = {0};
	char path[512] = {0};
	int port = 80;
	const char *rest;
	const char *slash;
	const char *colon;
	struct addrinfo hints;
	struct addrinfo *result = NULL;
	struct addrinfo *candidate;
	int fd = -1;
	int rc;
	int request_len;
	size_t used = 0;
	bool header_done = false;
	int content_length = -1;
	size_t body_start = 0;

	if (!url || strncmp(url, "http://", 7) != 0) {
		return -1;
	}
	rest = url + 7;
	slash = strchr(rest, '/');
	if (!slash || slash == rest || (size_t)(slash - rest) >= sizeof(host) ||
	    strlen(slash) >= sizeof(path)) {
		return -1;
	}
	memcpy(host, rest, (size_t)(slash - rest));
	strcpy(path, slash);
	colon = strchr(host, ':');
	if (colon) {
		port = atoi(colon + 1);
		host[colon - host] = '\0';
	}

	if (!token) {
		token = "";
	}
	request_len = snprintf(request, sizeof(buffers->request),
			       "POST %s HTTP/1.1\r\n"
			       "Host: %s\r\n"
			       "Content-Type: application/x-www-form-urlencoded\r\n"
			       "X-WhaleRein-Internal-Token: %s\r\n"
			       "Content-Length: %zu\r\n"
			       "Connection: close\r\n"
			       "\r\n"
			       "%s",
			       path, host, token, strlen(body), body);
	if (request_len <= 0 || (size_t)request_len >= sizeof(buffers->request)) {
		return -1;
	}

	memset(&hints, 0, sizeof(hints));
	hints.ai_family = AF_UNSPEC;
	hints.ai_socktype = SOCK_STREAM;
	{
		char port_text[16];

		snprintf(port_text, sizeof(port_text), "%d", port);
		if (getaddrinfo(host, port_text, &hints, &result) != 0) {
			return -1;
		}
	}
	for (candidate = result; candidate; candidate = candidate->ai_next) {
		fd = socket(candidate->ai_family, candidate->ai_socktype, candidate->ai_protocol);
		if (fd < 0) {
			continue;
		}
		{
			struct timeval tv;

			tv.tv_sec = timeout_ms / 1000;
			tv.tv_usec = (timeout_ms % 1000) * 1000;
			setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
			setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
		}
		if (connect(fd, candidate->ai_addr, candidate->ai_addrlen) == 0) {
			break;
		}
		close(fd);
		fd = -1;
	}
	freeaddrinfo(result);
	if (fd < 0) {
		return -1;
	}

	{
		size_t sent = 0;

		while (sent < (size_t)request_len) {
			ssize_t n = send(fd, request + sent, (size_t)request_len - sent, 0);

			if (n <= 0) {
				close(fd);
				return -1;
			}
			sent += (size_t)n;
		}
	}

	while (used < response_len - 1) {
		ssize_t n = recv(fd, response + used, response_len - 1 - used, 0);

		if (n <= 0) {
			break;
		}
		used += (size_t)n;
		response[used] = '\0';
		if (!header_done) {
			char *sep = strstr(response, "\r\n\r\n");

			if (sep) {
				const char *cursor = response;
				const char *headers_end = sep;

				header_done = true;
				body_start = (size_t)(sep - response) + 4;
				/* Status line. */
				{
					const char *line_end = strstr(cursor, "\r\n");

					if (!line_end || strncmp(cursor, "HTTP/1.", 7) != 0) {
						close(fd);
						return -1;
					}
					rc = atoi(cursor + 9);
					if (rc != 200) {
						close(fd);
						return -1;
					}
					cursor = line_end + 2;
				}
				while (cursor < headers_end) {
					const char *line_end = strstr(cursor, "\r\n");
					size_t line_len;

					if (!line_end || line_end > headers_end) {
						break;
					}
					line_len = (size_t)(line_end - cursor);
					if (line_len >= 15 && strncasecmp(cursor, "Content-Length:", 15) == 0) {
						content_length = atoi(cursor + 15);
					}
					cursor = line_end + 2;
				}
			}
		}
		if (header_done && content_length >= 0 && used - body_start >= (size_t)content_length) {
			break;
		}
	}
	close(fd);
	if (!header_done) {
		return -1;
	}
	memmove(response, response + body_start, used - body_start + 1);
	return 0;
}

bool form_append(char *body, size_t capacity, size_t *used, const char *label,
			const char *value)
{
	static const char hex[] = "0123456789ABCDEF";
	const unsigned char *p = (const unsigned char *)(value ? value : "");
	int prefix = snprintf(body + *used, capacity - *used, "%s%s=", *used ? "&" : "", label);

	if (prefix < 0 || (size_t)prefix >= capacity - *used) {
		return false;
	}
	*used += (size_t)prefix;
	for (; *p; p++) {
		bool literal = (*p >= 'A' && *p <= 'Z') || (*p >= 'a' && *p <= 'z') ||
			       (*p >= '0' && *p <= '9') || *p == '-' || *p == '_' ||
			       *p == '.' || *p == '~';
		size_t length = literal ? 1 : 3;

		if (length >= capacity - *used) {
			return false;
		}
		if (literal) {
			body[(*used)++] = (char)*p;
		} else {
			body[(*used)++] = '%';
			body[(*used)++] = hex[*p >> 4];
			body[(*used)++] = hex[*p & 15];
		}
	}
	body[*used] = '\0';
	return true;
}
