# Builds the WhaleRein Mosquitto broker plugin.
#
#   make                      # builds whalerein.so against the local broker headers
#   make MOSQUITTO_INCLUDE=... # uses a pinned Mosquitto source/include tree
#
# The deployment image builds this file inside a stage with the pinned
# Mosquitto 2.1.4 headers and copies only the shared object into the runtime.

CC ?= cc
MOSQUITTO_INCLUDE ?= /usr/include
CFLAGS ?= -O2 -Wall -Wextra -Werror -fPIC -std=c11 -D_POSIX_C_SOURCE=200809L -D_DEFAULT_SOURCE
UNAME_S := $(shell uname -s)

ifeq ($(UNAME_S),Darwin)
LDFLAGS ?= -shared -pthread -undefined dynamic_lookup
else
LDFLAGS ?= -shared -pthread
endif

OUTPUT ?= whalerein.so

SOURCES := whalerein.c acl_store.c control.c http_client.c
HEADERS := acl_store.h control.h http_client.h

.PHONY: all clean

all: $(OUTPUT)

$(OUTPUT): $(SOURCES) $(HEADERS)
	$(CC) $(CFLAGS) -I$(MOSQUITTO_INCLUDE) $(LDFLAGS) -o "$@" $(SOURCES)

clean:
	rm -f $(OUTPUT)
