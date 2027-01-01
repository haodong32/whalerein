package httpapi

import (
	"context"
	"net/http"
	"strings"
)

type routeSpec struct {
	method  string
	pattern string
	handler func(http.ResponseWriter, *http.Request, map[string]string)
	// noHead keeps the automatic HEAD companion off a GET route. It is set on
	// the relay ciphertext download, whose GET opens, reads and meters the
	// object body; a bodyless HEAD through that handler would charge and read
	// a whole object for zero delivered bytes. Such routes answer HEAD with the
	// regular 405 method error and omit HEAD from Allow.
	noHead bool
}

type router struct {
	mux         *http.ServeMux
	notFound    func(http.ResponseWriter, *http.Request)
	methodError func(http.ResponseWriter, *http.Request)
}

// allowedOrder is the deterministic order of the Allow header.
var allowedOrder = []string{
	http.MethodOptions, http.MethodGet, http.MethodHead,
	http.MethodPost, http.MethodPut, http.MethodPatch, http.MethodDelete,
}

func patternParamNames(pattern string) []string {
	var names []string
	for segment := range strings.SplitSeq(strings.TrimPrefix(pattern, "/"), "/") {
		if strings.HasPrefix(segment, "{") && strings.HasSuffix(segment, "}") {
			names = append(names, segment[1:len(segment)-1])
		}
	}
	return names
}

func newRouter(routes []routeSpec) *router {
	r := &router{mux: http.NewServeMux()}
	byPattern := make(map[string]map[string]bool)
	noHead := make(map[string]bool)
	allowByPattern := make(map[string]string)
	for _, spec := range routes {
		spec := spec
		paramNames := patternParamNames(spec.pattern)
		if byPattern[spec.pattern] == nil {
			byPattern[spec.pattern] = make(map[string]bool)
		}
		byPattern[spec.pattern][spec.method] = true
		if spec.noHead {
			noHead[spec.pattern] = true
		}
		muxPattern := spec.pattern
		if muxPattern == "/" {
			muxPattern = "/{$}"
		}
		r.mux.HandleFunc(spec.method+" "+muxPattern, func(w http.ResponseWriter, req *http.Request) {
			params := make(map[string]string, len(paramNames))
			for _, name := range paramNames {
				params[name] = req.PathValue(name)
			}
			if meta := requestMetaFrom(req.Context()); meta != nil {
				meta.route = spec.pattern
				meta.params = params
				if id, ok := params["request_id"]; ok {
					meta.requestID = id
				}
			}
			if spec.noHead && req.Method == http.MethodHead {
				// net/http's method patterns route HEAD to a GET pattern. A
				// noHead route opts out here, before the handler can open,
				// read or meter anything, and answers as the regular method
				// error with HEAD omitted from Allow.
				w.Header().Set("Allow", allowByPattern[spec.pattern])
				if r.methodError != nil {
					r.methodError(w, req)
					return
				}
				http.Error(w, http.StatusText(http.StatusMethodNotAllowed), http.StatusMethodNotAllowed)
				return
			}
			if req.Method == http.MethodHead {
				w = headResponseWriter{ResponseWriter: w}
			}
			spec.handler(w, req, params)
		})
	}
	// Register explicit OPTIONS and 405 Method Not Allowed fallbacks per pattern
	// so Go's stdlib ServeMux routes method mismatches to our JSON error handler.
	for pattern, methods := range byPattern {
		if methods[http.MethodGet] && !noHead[pattern] {
			methods[http.MethodHead] = true
		}
		methods[http.MethodOptions] = true
		allowed := make([]string, 0, len(methods))
		for _, method := range allowedOrder {
			if methods[method] {
				allowed = append(allowed, method)
			}
		}
		allowHeader := strings.Join(allowed, ", ")
		allowByPattern[pattern] = allowHeader
		muxPattern := pattern
		if muxPattern == "/" {
			muxPattern = "/{$}"
		}
		r.mux.HandleFunc(muxPattern, func(w http.ResponseWriter, req *http.Request) {
			w.Header().Set("Allow", allowHeader)
			if req.Method == http.MethodOptions {
				w.WriteHeader(http.StatusNoContent)
				return
			}
			if r.methodError != nil {
				r.methodError(w, req)
				return
			}
			http.Error(w, http.StatusText(http.StatusMethodNotAllowed), http.StatusMethodNotAllowed)
		})
	}
	r.mux.HandleFunc("/", func(w http.ResponseWriter, req *http.Request) {
		if r.notFound != nil {
			r.notFound(w, req)
			return
		}
		http.NotFound(w, req)
	})
	return r
}

func (r *router) ServeHTTP(w http.ResponseWriter, req *http.Request) {
	path := req.URL.Path
	if path != "/" && (!strings.HasPrefix(path, "/") || strings.HasSuffix(path, "/") || strings.Contains(path, "//")) {
		if r.notFound != nil {
			r.notFound(w, req)
			return
		}
		http.NotFound(w, req)
		return
	}
	r.mux.ServeHTTP(w, req)
}

// headResponseWriter discards the body of a HEAD response while forwarding
// status and headers.
type headResponseWriter struct {
	http.ResponseWriter
}

func (w headResponseWriter) Write(data []byte) (int, error) { return len(data), nil }

type metaKey struct{}

func withRequestMeta(ctx context.Context, meta *requestMeta) context.Context {
	return context.WithValue(ctx, metaKey{}, meta)
}

func requestMetaFrom(ctx context.Context) *requestMeta {
	meta, _ := ctx.Value(metaKey{}).(*requestMeta)
	return meta
}
