package s3payload_test

// The fake provider implements only the operations this adapter uses and
// validates both SigV4 query presignatures and header-signed management calls.
// It is local evidence for the adapter contract; it is not evidence that a real
// S3-compatible provider (for example COS) behaves identically.

import (
	"crypto/hmac"
	"crypto/md5"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/xml"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"sort"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"
)

type fakePart struct {
	etag string
	body []byte
}

type fakeUpload struct {
	key       string
	parts     map[int32]fakePart
	initiated time.Time
}

type fakeS3 struct {
	server *httptest.Server

	bucket    string
	region    string
	accessKey string
	secretKey string

	mu       sync.Mutex
	uploads  map[string]*fakeUpload
	objects  map[string][]byte
	etags    map[string]string
	metadata map[string]map[string]string
	// omitMetadata hides recorded custom metadata from HeadObject, modelling a
	// provider or object that was written before content digests were stored.
	omitMetadata    bool
	cosOnlyMetadata bool
	nextID          int
	failures        int

	// Fault injection. Tests toggle these between calls.
	failCreate         bool
	failPart           bool
	partHangup         bool
	failDelete         bool
	failHead           bool
	failGet            bool
	failList           bool
	failAbort          bool
	completeHangup     bool
	completeDefinitive bool
	abortStalls        bool

	// onComplete and onDelete run after the provider applied the operation and
	// before the response is written. They let a test break local storage at an
	// exact lifecycle boundary.
	onComplete func()
	onDelete   func()
	onCreate   func()
	onHead     func()

	hideObject   bool
	forgedLength *int64

	createCalls        int
	completeCall       int
	abortCalls         int
	deleteCalls        int
	deleteObjectsCalls int
	partCalls          int
	headCalls          int
	getCalls           int
}

func newFakeS3(t *testing.T) *fakeS3 {
	t.Helper()
	fake := &fakeS3{
		bucket:    "test-bucket",
		region:    "test-region",
		accessKey: "test-access-key",
		secretKey: "test-secret-key",
		uploads:   map[string]*fakeUpload{},
		objects:   map[string][]byte{},
		etags:     map[string]string{},
		metadata:  map[string]map[string]string{},
	}
	fake.server = httptest.NewServer(fake)
	t.Cleanup(fake.server.Close)
	return fake
}

func (f *fakeS3) setFailure(field *bool, value bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	*field = value
}

func (f *fakeS3) failureCount() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.failures
}

func (f *fakeS3) object(key string) ([]byte, bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	body, ok := f.objects[key]
	return append([]byte(nil), body...), ok
}

// setObjectBody replaces the bytes stored for one key without touching the
// upload-time metadata, modelling a provider-side overwrite or same-length
// wrong-body upload that metadata cannot detect. Real S3/COS assigns a new
// ETag whenever an object is replaced.
func (f *fakeS3) setObjectBody(key string, body []byte) {
	f.mu.Lock()
	defer f.mu.Unlock()
	copied := append([]byte(nil), body...)
	f.objects[key] = copied
	sum := md5.Sum(copied)
	f.etags[key] = `"` + hex.EncodeToString(sum[:]) + `"`
}

// removeObject deletes one stored object while leaving upload metadata intact,
// modelling an object that vanishes between HeadObject and the content read.
func (f *fakeS3) removeObject(key string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	delete(f.objects, key)
}

func (f *fakeS3) setCompleteHook(hook func()) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.onComplete = hook
}

func (f *fakeS3) setDeleteHook(hook func()) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.onDelete = hook
}

func (f *fakeS3) setCreateHook(hook func()) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.onCreate = hook
}

func (f *fakeS3) setHeadHook(hook func()) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.onHead = hook
}

// setCOSOnlyMetadata makes HeadObject expose custom metadata only through the
// COS x-cos-meta-* spelling, which the AWS SDK does not deserialize natively.
func (f *fakeS3) setCOSOnlyMetadata(cosOnly bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.cosOnlyMetadata = cosOnly
}

func (f *fakeS3) setOmitMetadata(omit bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.omitMetadata = omit
}

// setMetadataDigest rewrites the recorded content digest for one key, modelling
// a provider whose stored metadata no longer matches the reserved object.
func (f *fakeS3) setMetadataDigest(key, value string) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.metadata[key] == nil {
		f.metadata[key] = map[string]string{}
	}
	f.metadata[key]["whalerein-sha256"] = value
}

func (f *fakeS3) setHideObject(hidden bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.hideObject = hidden
}

func (f *fakeS3) setForgedLength(length int64) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.forgedLength = &length
}

func (f *fakeS3) counters() (create, complete, abort, part int) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.createCalls, f.completeCall, f.abortCalls, f.partCalls
}

// upload returns one provider multipart upload by id.
func (f *fakeS3) upload(uploadID string) (*fakeUpload, bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	upload, ok := f.uploads[uploadID]
	return upload, ok
}

func (f *fakeS3) uploadCount() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return len(f.uploads)
}

// deleteCounts reports single-key DeleteObject calls separately from bucket
// batch DeleteObjects calls, which the adapter must never use.
func (f *fakeS3) deleteCounts() (single, batch int) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.deleteCalls, f.deleteObjectsCalls
}

// readCounts reports metadata-only HeadObject calls and object-body GET calls
// separately so a verify path can prove it never downloads.
func (f *fakeS3) readCounts() (head, get int) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.headCalls, f.getCalls
}

func (f *fakeS3) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	query := r.URL.Query()
	// DeleteObjects is a bucket-level POST with a "delete" query parameter. It
	// is counted (and accepted) so a test can prove the adapter never uses it.
	if r.Method == http.MethodPost && query.Has("delete") {
		f.deleteObjects(w)
		return
	}
	// ListMultipartUploads is a bucket-level GET with "uploads".
	if r.Method == http.MethodGet && query.Has("uploads") {
		f.listUploads(w, r)
		return
	}
	bucket, key, ok := splitPath(r.URL.Path)
	if !ok || bucket != f.bucket {
		writeS3Error(w, http.StatusNotFound, "NoSuchBucket")
		return
	}
	switch {
	case r.Method == http.MethodPost && query.Has("uploads"):
		f.create(w, r, key)
	case r.Method == http.MethodPost && query.Has("uploadId"):
		f.complete(w, r, key, query.Get("uploadId"))
	case r.Method == http.MethodPut && query.Has("partNumber"):
		f.uploadPart(w, r, key, query)
	case r.Method == http.MethodGet && query.Has("uploadId"):
		f.listParts(w, r, key, query.Get("uploadId"))
	case r.Method == http.MethodGet:
		f.getObject(w, r, key)
	case r.Method == http.MethodHead:
		f.headObject(w, r, key)
	case r.Method == http.MethodDelete && query.Has("uploadId"):
		f.abort(w, r, key, query.Get("uploadId"))
	case r.Method == http.MethodDelete:
		f.delete(w, r, key)
	default:
		writeS3Error(w, http.StatusMethodNotAllowed, "MethodNotAllowed")
	}
}

func splitPath(raw string) (bucket, key string, ok bool) {
	trimmed := strings.TrimPrefix(raw, "/")
	index := strings.IndexByte(trimmed, '/')
	if index <= 0 || index == len(trimmed)-1 {
		return "", "", false
	}
	return trimmed[:index], trimmed[index+1:], true
}

func (f *fakeS3) create(w http.ResponseWriter, r *http.Request, key string) {
	if !f.verifyAuth(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	f.mu.Lock()
	if f.failCreate {
		f.mu.Unlock()
		writeS3Error(w, http.StatusInternalServerError, "InternalError")
		return
	}
	f.nextID++
	id := fmt.Sprintf("upload-%d", f.nextID)
	f.uploads[id] = &fakeUpload{key: key, parts: map[int32]fakePart{}, initiated: time.Now()}
	recorded := map[string]string{}
	for name, values := range r.Header {
		lower := strings.ToLower(name)
		if strings.HasPrefix(lower, "x-amz-meta-") && len(values) > 0 {
			recorded[strings.TrimPrefix(lower, "x-amz-meta-")] = values[0]
		}
	}
	if len(recorded) > 0 {
		f.metadata[key] = recorded
	}
	f.createCalls++
	callback := f.onCreate
	f.mu.Unlock()
	if callback != nil {
		callback()
	}
	w.Header().Set("Content-Type", "application/xml")
	fmt.Fprintf(w, `<InitiateMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Bucket>%s</Bucket><Key>%s</Key><UploadId>%s</UploadId></InitiateMultipartUploadResult>`, f.bucket, key, id)
}

func (f *fakeS3) uploadPart(w http.ResponseWriter, r *http.Request, key string, query url.Values) {
	if !f.verifyPresign(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	f.mu.Lock()
	failPart := f.failPart
	partHangup := f.partHangup
	f.mu.Unlock()
	if failPart {
		writeS3Error(w, http.StatusInternalServerError, "InternalError")
		return
	}
	if partHangup {
		closeConnection(w)
		return
	}
	signed := strings.Split(query.Get("X-Amz-SignedHeaders"), ";")
	signedSet := map[string]bool{}
	for _, name := range signed {
		signedSet[name] = true
	}
	// The contract requires the part URL to sign both the exact length and the
	// content MD5, not merely to accept headers supplied by the receiver.
	if !signedSet["content-length"] || !signedSet["content-md5"] {
		writeS3Error(w, http.StatusForbidden, "MissingSignedHeader")
		return
	}
	number, err := strconv.Atoi(query.Get("partNumber"))
	if err != nil || number < 1 || number > 10000 {
		writeS3Error(w, http.StatusBadRequest, "InvalidPartNumber")
		return
	}
	uploadID := query.Get("uploadId")
	body, err := io.ReadAll(r.Body)
	if err != nil {
		writeS3Error(w, http.StatusBadRequest, "IncompleteBody")
		return
	}
	if int64(len(body)) != r.ContentLength {
		writeS3Error(w, http.StatusBadRequest, "IncompleteBody")
		return
	}
	declaredMD5 := r.Header.Get("Content-Md5")
	sum := md5.Sum(body)
	actualMD5 := base64.StdEncoding.EncodeToString(sum[:])
	f.mu.Lock()
	f.partCalls++
	f.mu.Unlock()
	if declaredMD5 == "" || declaredMD5 != actualMD5 {
		writeS3Error(w, http.StatusBadRequest, "BadDigest")
		return
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	upload, ok := f.uploads[uploadID]
	if !ok || upload.key != key {
		writeS3Error(w, http.StatusNotFound, "NoSuchUpload")
		return
	}
	etag := `"` + hex.EncodeToString(sum[:]) + `"`
	upload.parts[int32(number)] = fakePart{etag: etag, body: append([]byte(nil), body...)}
	w.Header().Set("ETag", etag)
	w.WriteHeader(http.StatusOK)
}

type completeRequest struct {
	Parts []completePart `xml:"Part"`
}

type completePart struct {
	PartNumber int32  `xml:"PartNumber"`
	ETag       string `xml:"ETag"`
}

func (f *fakeS3) complete(w http.ResponseWriter, r *http.Request, key, uploadID string) {
	if !f.verifyAuth(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	body, err := io.ReadAll(r.Body)
	if err != nil {
		writeS3Error(w, http.StatusBadRequest, "IncompleteBody")
		return
	}
	var request completeRequest
	if err := xml.Unmarshal(body, &request); err != nil || len(request.Parts) == 0 {
		writeS3Error(w, http.StatusBadRequest, "MalformedXML")
		return
	}
	f.mu.Lock()
	f.completeCall++
	hangup := f.completeHangup
	definitive := f.completeDefinitive
	f.mu.Unlock()
	if definitive {
		writeS3Error(w, http.StatusBadRequest, "InvalidPart")
		return
	}
	if hangup {
		// Commit first so the test models a provider that applied completion
		// before the response was lost.
		f.commit(key, uploadID, request.Parts)
		closeConnection(w)
		return
	}
	if !f.commit(key, uploadID, request.Parts) {
		writeS3Error(w, http.StatusNotFound, "NoSuchUpload")
		return
	}
	f.mu.Lock()
	etag := f.etags[key]
	callback := f.onComplete
	f.mu.Unlock()
	if callback != nil {
		callback()
	}
	w.Header().Set("Content-Type", "application/xml")
	fmt.Fprintf(w, `<CompleteMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Bucket>%s</Bucket><Key>%s</Key><ETag>%s</ETag></CompleteMultipartUploadResult>`, f.bucket, key, etag)
}

// commit validates the submitted part list against the stored parts and
// materializes the object. It returns false when the upload is gone.
func (f *fakeS3) commit(key, uploadID string, submitted []completePart) bool {
	f.mu.Lock()
	defer f.mu.Unlock()
	upload, ok := f.uploads[uploadID]
	if !ok || upload.key != key {
		return false
	}
	last := int32(0)
	var data []byte
	md5s := make([][]byte, 0, len(submitted))
	for _, part := range submitted {
		if part.PartNumber <= last || part.PartNumber > int32(len(upload.parts))+10000 {
			return false
		}
		last = part.PartNumber
		stored, ok := upload.parts[part.PartNumber]
		if !ok || stored.etag != part.ETag {
			return false
		}
		data = append(data, stored.body...)
		raw := strings.Trim(stored.etag, `"`)
		decoded, err := hex.DecodeString(raw)
		if err != nil {
			return false
		}
		md5s = append(md5s, decoded)
	}
	combined := md5.New()
	for _, item := range md5s {
		combined.Write(item)
	}
	f.objects[key] = append([]byte(nil), data...)
	f.etags[key] = `"` + hex.EncodeToString(combined.Sum(nil)) + "-" + strconv.Itoa(len(submitted)) + `"`
	delete(f.uploads, uploadID)
	return true
}

func (f *fakeS3) abort(w http.ResponseWriter, r *http.Request, key, uploadID string) {
	if !f.verifyAuth(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failAbort {
		writeS3Error(w, http.StatusInternalServerError, "InternalError")
		return
	}
	f.abortCalls++
	upload, ok := f.uploads[uploadID]
	if !ok || upload.key != key {
		writeS3Error(w, http.StatusNotFound, "NoSuchUpload")
		return
	}
	if !f.abortStalls {
		delete(f.uploads, uploadID)
	}
	w.WriteHeader(http.StatusNoContent)
}

type listPartsResult struct {
	XMLName     xml.Name   `xml:"ListPartsResult"`
	Bucket      string     `xml:"Bucket"`
	Key         string     `xml:"Key"`
	UploadID    string     `xml:"UploadId"`
	IsTruncated bool       `xml:"IsTruncated"`
	Parts       []listPart `xml:"Part"`
}

type listPart struct {
	PartNumber int32  `xml:"PartNumber"`
	ETag       string `xml:"ETag"`
	Size       int64  `xml:"Size"`
}

func (f *fakeS3) listParts(w http.ResponseWriter, r *http.Request, key, uploadID string) {
	if !f.verifyAuth(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	f.mu.Lock()
	if f.failList {
		f.mu.Unlock()
		writeS3Error(w, http.StatusInternalServerError, "InternalError")
		return
	}
	upload, ok := f.uploads[uploadID]
	if !ok || upload.key != key {
		f.mu.Unlock()
		writeS3Error(w, http.StatusNotFound, "NoSuchUpload")
		return
	}
	result := listPartsResult{Bucket: f.bucket, Key: key, UploadID: uploadID}
	numbers := make([]int, 0, len(upload.parts))
	for number := range upload.parts {
		numbers = append(numbers, int(number))
	}
	sort.Ints(numbers)
	for _, number := range numbers {
		part := upload.parts[int32(number)]
		result.Parts = append(result.Parts, listPart{PartNumber: int32(number), ETag: part.etag, Size: int64(len(part.body))})
	}
	f.mu.Unlock()
	w.Header().Set("Content-Type", "application/xml")
	_ = xml.NewEncoder(w).Encode(result)
}

func (f *fakeS3) headObject(w http.ResponseWriter, r *http.Request, key string) {
	if !f.verifyAuth(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	f.mu.Lock()
	if f.failHead {
		f.mu.Unlock()
		writeS3Error(w, http.StatusInternalServerError, "InternalError")
		return
	}
	f.headCalls++
	body, ok := f.objects[key]
	hidden := f.hideObject
	forged := f.forgedLength
	callback := f.onHead
	if !ok || hidden {
		f.mu.Unlock()
		writeS3Error(w, http.StatusNotFound, "NotFound")
		if callback != nil {
			callback()
		}
		return
	}
	length := len(body)
	if forged != nil {
		length = int(*forged)
	}
	w.Header().Set("Content-Length", strconv.Itoa(length))
	w.Header().Set("ETag", f.etags[key])
	if !f.omitMetadata {
		prefix := "x-amz-meta-"
		if f.cosOnlyMetadata {
			prefix = "x-cos-meta-"
		}
		for name, value := range f.metadata[key] {
			w.Header().Set(prefix+name, value)
		}
	}
	w.WriteHeader(http.StatusOK)
	f.mu.Unlock()
	if callback != nil {
		callback()
	}
}

func (f *fakeS3) getObject(w http.ResponseWriter, r *http.Request, key string) {
	f.mu.Lock()
	f.getCalls++
	failGet := f.failGet
	f.mu.Unlock()
	if failGet {
		writeS3Error(w, http.StatusInternalServerError, "InternalError")
		return
	}
	// Presigned GET serves download plans; the adapter's own SigV4-authenticated
	// GET is used for actual-content verification. Both are valid S3 access.
	if !f.verifyAuth(r) && !f.verifyPresign(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	f.mu.Lock()
	body, ok := f.objects[key]
	etag := f.etags[key]
	f.mu.Unlock()
	if !ok {
		writeS3Error(w, http.StatusNotFound, "NoSuchKey")
		return
	}
	w.Header().Set("Content-Length", strconv.Itoa(len(body)))
	if etag != "" {
		w.Header().Set("ETag", etag)
	}
	w.Header().Set("Content-Type", "application/octet-stream")
	w.WriteHeader(http.StatusOK)
	_, _ = w.Write(body)
}

func (f *fakeS3) delete(w http.ResponseWriter, r *http.Request, key string) {
	if !f.verifyAuth(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.failDelete {
		writeS3Error(w, http.StatusInternalServerError, "InternalError")
		return
	}
	f.deleteCalls++
	delete(f.objects, key)
	delete(f.etags, key)
	callback := f.onDelete
	if callback != nil {
		callback()
	}
	w.WriteHeader(http.StatusNoContent)
}

// deleteObjects models the bucket-batch API the adapter must avoid. A call is
// recorded rather than rejected so a regression is visible in the counter.
func (f *fakeS3) deleteObjects(w http.ResponseWriter) {
	f.mu.Lock()
	f.deleteObjectsCalls++
	f.mu.Unlock()
	w.Header().Set("Content-Type", "application/xml")
	w.WriteHeader(http.StatusOK)
	fmt.Fprint(w, `<DeleteResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"></DeleteResult>`)
}

func writeS3Error(w http.ResponseWriter, status int, code string) {
	w.Header().Set("Content-Type", "application/xml")
	w.WriteHeader(status)
	fmt.Fprintf(w, `<Error><Code>%s</Code><Message>fake provider error</Message></Error>`, code)
}

func closeConnection(w http.ResponseWriter) {
	hijacker, ok := w.(http.Hijacker)
	if !ok {
		return
	}
	connection, _, err := hijacker.Hijack()
	if err == nil {
		_ = connection.Close()
	}
}

// verifyAuth checks a header-signed management request. It verifies the
// credential scope and signature shape; payload hashing is not reimplemented
// because the presigned reads and writes above already prove SigV4 correctness.
// setUploadInitiated backdates one provider upload so the age sweep can see it
// as stale without sleeping.
func (f *fakeS3) setUploadInitiated(uploadID string, initiated time.Time) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if upload, ok := f.uploads[uploadID]; ok {
		upload.initiated = initiated
	}
}

type listUploadsResult struct {
	XMLName            xml.Name     `xml:"ListMultipartUploadsResult"`
	Bucket             string       `xml:"Bucket"`
	KeyMarker          string       `xml:"KeyMarker"`
	UploadIDMarker     string       `xml:"UploadIdMarker"`
	NextKeyMarker      string       `xml:"NextKeyMarker,omitempty"`
	NextUploadIDMarker string       `xml:"NextUploadIdMarker,omitempty"`
	IsTruncated        bool         `xml:"IsTruncated"`
	Uploads            []listUpload `xml:"Upload"`
}

type listUpload struct {
	Key       string `xml:"Key"`
	UploadID  string `xml:"UploadId"`
	Initiated string `xml:"Initiated,omitempty"`
}

func (f *fakeS3) listUploads(w http.ResponseWriter, r *http.Request) {
	if !f.verifyAuth(r) {
		writeS3Error(w, http.StatusForbidden, "SignatureDoesNotMatch")
		return
	}
	f.mu.Lock()
	ids := make([]string, 0, len(f.uploads))
	for id := range f.uploads {
		ids = append(ids, id)
	}
	sort.Strings(ids)
	result := listUploadsResult{Bucket: f.bucket, IsTruncated: false}
	for _, id := range ids {
		upload := f.uploads[id]
		result.Uploads = append(result.Uploads, listUpload{
			Key: upload.key, UploadID: id, Initiated: upload.initiated.UTC().Format(time.RFC3339),
		})
	}
	f.mu.Unlock()
	w.Header().Set("Content-Type", "application/xml")
	_ = xml.NewEncoder(w).Encode(result)
}

func (f *fakeS3) verifyAuth(r *http.Request) bool {
	header := r.Header.Get("Authorization")
	if !strings.HasPrefix(header, "AWS4-HMAC-SHA256 ") {
		return false
	}
	if !strings.Contains(header, "Credential="+f.accessKey+"/") ||
		!strings.Contains(header, "/"+f.region+"/s3/aws4_request") {
		return false
	}
	signature := ""
	for _, field := range strings.Split(header, ",") {
		field = strings.TrimSpace(field)
		if strings.HasPrefix(field, "Signature=") {
			signature = strings.TrimPrefix(field, "Signature=")
		}
	}
	return len(signature) == 64
}

// verifyPresign validates the SigV4 query signature exactly as a provider
// would. An unsigned request (the private-URL test) is a plain authorization
// miss and is not counted as a signature failure.
func (f *fakeS3) verifyPresign(r *http.Request) bool {
	query := r.URL.Query()
	if query.Get("X-Amz-Algorithm") == "" {
		return false
	}
	if !f.checkPresign(r) {
		f.mu.Lock()
		f.failures++
		f.mu.Unlock()
		return false
	}
	return true
}

func (f *fakeS3) checkPresign(r *http.Request) bool {
	query := r.URL.Query()
	if query.Get("X-Amz-Algorithm") != "AWS4-HMAC-SHA256" {
		return false
	}
	credential := query.Get("X-Amz-Credential")
	parts := strings.Split(credential, "/")
	if len(parts) != 5 || parts[0] != f.accessKey || parts[2] != f.region || parts[3] != "s3" || parts[4] != "aws4_request" {
		return false
	}
	amzDate := query.Get("X-Amz-Date")
	expires, err := strconv.Atoi(query.Get("X-Amz-Expires"))
	if err != nil || expires <= 0 || expires > 604800 {
		return false
	}
	signedHeaders := query.Get("X-Amz-SignedHeaders")
	if signedHeaders == "" {
		return false
	}
	provided := query.Get("X-Amz-Signature")
	if len(provided) != 64 {
		return false
	}
	names := strings.Split(signedHeaders, ";")
	var canonicalHeaders strings.Builder
	for _, name := range names {
		var value string
		switch name {
		case "host":
			value = r.Host
		case "content-length":
			value = strconv.FormatInt(r.ContentLength, 10)
		default:
			value = r.Header.Get(name)
		}
		canonicalHeaders.WriteString(name)
		canonicalHeaders.WriteString(":")
		canonicalHeaders.WriteString(strings.TrimSpace(value))
		canonicalHeaders.WriteString("\n")
	}
	payloadHash := query.Get("X-Amz-Content-Sha256")
	if payloadHash == "" {
		payloadHash = "UNSIGNED-PAYLOAD"
	}
	canonicalRequest := strings.Join([]string{
		r.Method,
		r.URL.EscapedPath(),
		canonicalQuery(query),
		canonicalHeaders.String(),
		signedHeaders,
		payloadHash,
	}, "\n")
	scope := strings.Join(parts[1:], "/")
	stringToSign := strings.Join([]string{
		"AWS4-HMAC-SHA256",
		amzDate,
		scope,
		hex.EncodeToString(hashSHA256([]byte(canonicalRequest))),
	}, "\n")
	key := signingKey(f.secretKey, parts[1], f.region, "s3")
	expected := hex.EncodeToString(hmacSHA256(key, []byte(stringToSign)))
	return hmac.Equal([]byte(expected), []byte(provided))
}

func canonicalQuery(query url.Values) string {
	params := make([]string, 0, len(query))
	for key, values := range query {
		if key == "X-Amz-Signature" {
			continue
		}
		for _, value := range values {
			params = append(params, awsEscape(key)+"="+awsEscape(value))
		}
	}
	sort.Strings(params)
	return strings.Join(params, "&")
}

func awsEscape(value string) string {
	return strings.ReplaceAll(url.QueryEscape(value), "+", "%20")
}

func hashSHA256(value []byte) []byte {
	sum := sha256.Sum256(value)
	return sum[:]
}

func hmacSHA256(key, value []byte) []byte {
	mac := hmac.New(sha256.New, key)
	mac.Write(value)
	return mac.Sum(nil)
}

func signingKey(secret, date, region, service string) []byte {
	dateKey := hmacSHA256([]byte("AWS4"+secret), []byte(date))
	regionKey := hmacSHA256(dateKey, []byte(region))
	serviceKey := hmacSHA256(regionKey, []byte(service))
	return hmacSHA256(serviceKey, []byte("aws4_request"))
}

// parsedExpiry returns X-Amz-Expires from a presigned URL.
func parsedExpiry(t *testing.T, rawURL string) int {
	t.Helper()
	parsed, err := url.Parse(rawURL)
	if err != nil {
		t.Fatalf("parse presigned url: %v", err)
	}
	value, err := strconv.Atoi(parsed.Query().Get("X-Amz-Expires"))
	if err != nil {
		t.Fatalf("read presign expiry: %v", err)
	}
	return value
}
