// Command cos_cleanup lists or deletes objects and incomplete multipart uploads
// under one run-scoped COS/S3 prefix.
//
// It is part of the attachment S3/COS end-to-end harness, not the product. It
// uses the same AWS SDK v2 addressing as Access. With -key it deletes exactly
// one object inside that prefix, which the self-heal scenario uses to simulate
// an out-of-band provider deletion. The tool never prints a credential, signed
// URL or object body.
//
// Output is line-oriented and stable for scripts:
//
//	COS_PREFIX=<prefix> OBJECTS=<n> BYTES=<b> MULTIPARTS=<m>
//	COS_DELETED=<n> COS_ABORTED=<m> COS_REMAINING=0 MULTIPARTS=0
//
// listObjectsV2 alone cannot see a multipart upload that never completed, so
// every invocation also lists multipart uploads. Cleanup aborts them and fails
// if any object or upload remains.
package main

import (
	"context"
	"flag"
	"fmt"
	"os"
	"strings"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/credentials"
	"github.com/aws/aws-sdk-go-v2/service/s3"
)

const (
	defaultEndpoint = "https://cos.ap-beijing.myqcloud.com"
	defaultBucket   = "whalerein-staging-1310819294"
	defaultRegion   = "ap-beijing"
)

type listedObject struct {
	key  string
	size int64
}

type listedUpload struct {
	key      string
	uploadID string
}

func fail(code int, format string, args ...any) {
	fmt.Fprintf(os.Stderr, "cos_cleanup: "+format+"\n", args...)
	os.Exit(code)
}

func main() {
	prefix := flag.String("prefix", "", "run-scoped key prefix (required)")
	key := flag.String("key", "", "delete exactly this one key; it must be inside -prefix")
	doDelete := flag.Bool("delete", true, "delete matching objects; false only lists")
	multipart := flag.Bool("multipart", true, "list incomplete multipart uploads and abort them on delete")
	forcePathStyle := flag.Bool("force-path-style", envBool("COS_FORCE_PATH_STYLE"),
		"use path-style addressing (S3-compatible providers such as MinIO; forbidden for COS)")
	flag.Parse()

	clean := strings.Trim(strings.TrimSpace(*prefix), "/")
	if clean == "" || !strings.Contains(clean, "/") || strings.Contains(clean, "..") {
		fail(2, "-prefix must be a non-empty run-scoped path such as whalerein-e2e/<run>")
	}
	bucket := envOr("COS_BUCKET", defaultBucket)
	region := envOr("COS_REGION", defaultRegion)
	endpoint := envOr("COS_ENDPOINT", defaultEndpoint)
	if *forcePathStyle && strings.Contains(endpoint, "myqcloud.com") {
		fail(2, "Tencent COS rejects path-style addressing (PathStyleDomainForbidden)")
	}
	id := strings.TrimSpace(os.Getenv("COS_SECRET_ID"))
	secret := strings.TrimSpace(os.Getenv("COS_SECRET_KEY"))
	if id == "" || secret == "" {
		fail(2, "COS_SECRET_ID and COS_SECRET_KEY are required")
	}
	token := strings.TrimSpace(os.Getenv("COS_SESSION_TOKEN"))
	if token == "" {
		token = strings.TrimSpace(os.Getenv("COS_SECURITY_TOKEN"))
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	client := s3.New(s3.Options{
		Region:                     region,
		Credentials:                credentials.NewStaticCredentialsProvider(id, secret, token),
		BaseEndpoint:               aws.String(endpoint),
		UsePathStyle:               *forcePathStyle,
		RequestChecksumCalculation: aws.RequestChecksumCalculationWhenRequired,
		ResponseChecksumValidation: aws.ResponseChecksumValidationWhenRequired,
		RetryMaxAttempts:           3,
	})

	objects := listObjects(ctx, client, bucket, clean)
	uploads := listMultipartUploads(ctx, client, bucket, clean)
	var bytes int64
	for _, object := range objects {
		bytes += object.size
	}
	fmt.Printf("COS_PREFIX=%s OBJECTS=%d BYTES=%d MULTIPARTS=%d\n",
		clean, len(objects), bytes, len(uploads))

	if target := strings.TrimSpace(*key); target != "" {
		if !strings.HasPrefix(target, clean+"/") || target == clean+"/" || strings.Contains(target, "..") {
			fail(2, "-key must be one object key inside -prefix")
		}
		found := false
		for _, object := range objects {
			if object.key == target {
				found = true
				break
			}
		}
		if !found {
			fail(1, "key is not present under the prefix")
		}
		if !*doDelete {
			return
		}
		if _, err := client.DeleteObject(ctx, &s3.DeleteObjectInput{
			Bucket: aws.String(bucket),
			Key:    aws.String(target),
		}); err != nil {
			fail(1, "delete failed: %v", err)
		}
		remaining := listObjects(ctx, client, bucket, clean)
		for _, object := range remaining {
			if object.key == target {
				fail(1, "deleted key is still present under the prefix")
			}
		}
		fmt.Printf("COS_KEY_DELETED=1 COS_REMAINING=%d MULTIPARTS=%d\n",
			len(remaining), len(uploads))
		return
	}

	if !*doDelete {
		return
	}
	deleted := 0
	for _, object := range objects {
		if _, err := client.DeleteObject(ctx, &s3.DeleteObjectInput{
			Bucket: aws.String(bucket),
			Key:    aws.String(object.key),
		}); err != nil {
			fail(1, "delete failed: %v", err)
		}
		deleted++
	}
	aborted := 0
	if *multipart {
		for _, upload := range uploads {
			if _, err := client.AbortMultipartUpload(ctx, &s3.AbortMultipartUploadInput{
				Bucket:   aws.String(bucket),
				Key:      aws.String(upload.key),
				UploadId: aws.String(upload.uploadID),
			}); err != nil {
				fail(1, "abort multipart failed: %v", err)
			}
			aborted++
		}
	}
	remaining := listObjects(ctx, client, bucket, clean)
	remainingUploads := listMultipartUploads(ctx, client, bucket, clean)
	fmt.Printf("COS_DELETED=%d COS_ABORTED=%d COS_REMAINING=%d MULTIPARTS=%d\n",
		deleted, aborted, len(remaining), len(remainingUploads))
	if len(remaining) != 0 {
		fail(1, "objects remain under the test prefix")
	}
	if len(remainingUploads) != 0 {
		fail(1, "incomplete multipart uploads remain under the test prefix")
	}
}

func envOr(name, fallback string) string {
	if value := strings.TrimSpace(os.Getenv(name)); value != "" {
		return value
	}
	return fallback
}

func envBool(name string) bool {
	switch strings.ToLower(strings.TrimSpace(os.Getenv(name))) {
	case "1", "true", "yes", "on":
		return true
	default:
		return false
	}
}

func listObjects(ctx context.Context, client *s3.Client, bucket, prefix string) []listedObject {
	var objects []listedObject
	paginator := s3.NewListObjectsV2Paginator(client, &s3.ListObjectsV2Input{
		Bucket: aws.String(bucket),
		Prefix: aws.String(prefix + "/"),
	})
	for paginator.HasMorePages() {
		page, err := paginator.NextPage(ctx)
		if err != nil {
			fail(1, "list failed: %v", err)
		}
		for _, object := range page.Contents {
			if object.Key == nil || !strings.HasPrefix(*object.Key, prefix+"/") {
				fail(1, "provider returned a key outside the requested prefix")
			}
			objects = append(objects, listedObject{
				key:  *object.Key,
				size: aws.ToInt64(object.Size),
			})
		}
	}
	return objects
}

func listMultipartUploads(ctx context.Context, client *s3.Client, bucket, prefix string) []listedUpload {
	var uploads []listedUpload
	paginator := s3.NewListMultipartUploadsPaginator(client, &s3.ListMultipartUploadsInput{
		Bucket: aws.String(bucket),
		Prefix: aws.String(prefix + "/"),
	})
	for paginator.HasMorePages() {
		page, err := paginator.NextPage(ctx)
		if err != nil {
			fail(1, "list multipart uploads failed: %v", err)
		}
		for _, upload := range page.Uploads {
			if upload.Key == nil || upload.UploadId == nil {
				fail(1, "provider returned an incomplete multipart upload record")
			}
			if !strings.HasPrefix(*upload.Key, prefix+"/") {
				fail(1, "provider returned a multipart key outside the requested prefix")
			}
			uploads = append(uploads, listedUpload{
				key:      *upload.Key,
				uploadID: *upload.UploadId,
			})
		}
	}
	return uploads
}
