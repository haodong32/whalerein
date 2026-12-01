// Command cos_cleanup deletes every object under one run-scoped COS prefix.
//
// It is part of the attachment S3/COS end-to-end harness, not the product. It
// uses the same AWS SDK v2 virtual-hosted addressing as Access so a cleanup
// proves the test prefix can be removed with the same credentials and endpoint.
// The tool never prints a credential, signed URL or object body.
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

const endpoint = "https://cos.ap-beijing.myqcloud.com"
const bucket = "whalerein-staging-1310819294"
const region = "ap-beijing"

func main() {
	prefix := flag.String("prefix", "", "run-scoped key prefix to delete (required)")
	doDelete := flag.Bool("delete", true, "delete matching objects; false only lists")
	flag.Parse()

	clean := strings.Trim(strings.TrimSpace(*prefix), "/")
	if clean == "" || !strings.Contains(clean, "/") || strings.Contains(clean, "..") {
		fmt.Fprintln(os.Stderr, "cos_cleanup: -prefix must be a non-empty run-scoped path such as whalerein-e2e/<run>")
		os.Exit(2)
	}
	id := strings.TrimSpace(os.Getenv("COS_SECRET_ID"))
	key := strings.TrimSpace(os.Getenv("COS_SECRET_KEY"))
	if id == "" || key == "" {
		fmt.Fprintln(os.Stderr, "cos_cleanup: COS_SECRET_ID and COS_SECRET_KEY are required")
		os.Exit(2)
	}
	token := strings.TrimSpace(os.Getenv("COS_SESSION_TOKEN"))
	if token == "" {
		token = strings.TrimSpace(os.Getenv("COS_SECURITY_TOKEN"))
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	client := s3.New(s3.Options{
		Region:                     region,
		Credentials:                credentials.NewStaticCredentialsProvider(id, key, token),
		BaseEndpoint:               aws.String(endpoint),
		UsePathStyle:               false,
		RequestChecksumCalculation: aws.RequestChecksumCalculationWhenRequired,
		ResponseChecksumValidation: aws.ResponseChecksumValidationWhenRequired,
		RetryMaxAttempts:           3,
	})

	var objects []string
	var bytes int64
	paginator := s3.NewListObjectsV2Paginator(client, &s3.ListObjectsV2Input{
		Bucket: aws.String(bucket),
		Prefix: aws.String(clean + "/"),
	})
	for paginator.HasMorePages() {
		page, err := paginator.NextPage(ctx)
		if err != nil {
			fmt.Fprintf(os.Stderr, "cos_cleanup: list failed: %v\n", err)
			os.Exit(1)
		}
		for _, object := range page.Contents {
			if object.Key == nil || !strings.HasPrefix(*object.Key, clean+"/") {
				fmt.Fprintln(os.Stderr, "cos_cleanup: provider returned a key outside the requested prefix")
				os.Exit(1)
			}
			objects = append(objects, *object.Key)
			bytes += aws.ToInt64(object.Size)
		}
	}
	fmt.Printf("COS_PREFIX=%s OBJECTS=%d BYTES=%d\n", clean, len(objects), bytes)
	if !*doDelete {
		return
	}
	deleted := 0
	for _, object := range objects {
		if _, err := client.DeleteObject(ctx, &s3.DeleteObjectInput{
			Bucket: aws.String(bucket),
			Key:    aws.String(object),
		}); err != nil {
			fmt.Fprintf(os.Stderr, "cos_cleanup: delete failed: %v\n", err)
			os.Exit(1)
		}
		deleted++
	}
	remaining := 0
	paginator = s3.NewListObjectsV2Paginator(client, &s3.ListObjectsV2Input{
		Bucket: aws.String(bucket),
		Prefix: aws.String(clean + "/"),
	})
	for paginator.HasMorePages() {
		page, err := paginator.NextPage(ctx)
		if err != nil {
			fmt.Fprintf(os.Stderr, "cos_cleanup: verify list failed: %v\n", err)
			os.Exit(1)
		}
		remaining += len(page.Contents)
	}
	fmt.Printf("COS_DELETED=%d COS_REMAINING=%d\n", deleted, remaining)
	if remaining != 0 {
		fmt.Fprintln(os.Stderr, "cos_cleanup: objects remain under the test prefix")
		os.Exit(1)
	}
}
