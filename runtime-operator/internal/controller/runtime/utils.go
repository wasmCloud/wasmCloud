package runtime

import (
	"context"
	"crypto/sha256"
	"errors"
	"fmt"
	"hash/fnv"
	"strings"

	"github.com/distribution/reference"
	"github.com/docker/cli/cli/config/configfile"
	"github.com/docker/cli/cli/config/credentials"
	"go.wasmcloud.dev/runtime-operator/v2/api/condition"
	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/runtime/schema"
	"k8s.io/apimachinery/pkg/util/rand"
	"k8s.io/apimachinery/pkg/util/uuid"
	"k8s.io/client-go/tools/events"
	"k8s.io/client-go/util/retry"
	"sigs.k8s.io/controller-runtime/pkg/client"
)

// deleteObservedObject refuses to delete a replacement with the same name or
// an object whose state changed after the controller decided to remove it.
func deleteObservedObject(ctx context.Context, c client.Client, obj client.Object) error {
	uid, version := obj.GetUID(), obj.GetResourceVersion()
	return client.IgnoreNotFound(c.Delete(ctx, obj, client.Preconditions{UID: &uid, ResourceVersion: &version}))
}

// rereadVerdict is what deleteObservedWithReread does with a snapshot.
type rereadVerdict int

const (
	// deleteSnapshot deletes the snapshot under its UID and resource version.
	deleteSnapshot rereadVerdict = iota
	// spareSnapshot leaves the object in place.
	spareSnapshot
	// snapshotGone leaves the object alone because it is already as good as
	// gone: replaced by a same-name object, or already deleting.
	snapshotGone
)

// errNoAPIReader reports a reconciler used without the uncached reader its
// conflict path needs, usually because SetupWithManager was not called.
var errNoAPIReader = errors.New("no uncached API reader configured; call SetupWithManager")

// deleteObservedWithReread deletes observed if verdict allows it, guarded by its
// UID and resource version. A conflict means the object changed since it was
// read, so it is reread through reader (uncached) and verdict decides again on
// the fresh copy, until the retries run out. newObject returns an empty object
// of observed's type to read into.
//
// It reports whether the object is gone: deleted here, not found, or judged
// snapshotGone.
func deleteObservedWithReread[T client.Object](
	ctx context.Context, c client.Client, reader client.Reader, observed T,
	newObject func() T, verdict func(snapshot T) rereadVerdict,
) (bool, error) {
	if reader == nil {
		return false, errNoAPIReader
	}
	snapshot, reread := observed, false
	gone := false
	err := retry.RetryOnConflict(retry.DefaultRetry, func() error {
		if reread {
			snapshot = newObject()
			if err := reader.Get(ctx, client.ObjectKeyFromObject(observed), snapshot); err != nil {
				gone = apierrors.IsNotFound(err)
				return client.IgnoreNotFound(err)
			}
		}
		switch verdict(snapshot) {
		case spareSnapshot:
			return nil
		case snapshotGone:
			gone = true
			return nil
		}
		err := deleteObservedObject(ctx, c, snapshot)
		reread = apierrors.IsConflict(err)
		gone = err == nil
		return err
	})
	return gone, err
}

func translatePullPolicy(policy corev1.PullPolicy) runtimev2.ImagePullPolicy {
	switch policy {
	case corev1.PullAlways:
		return runtimev2.ImagePullPolicy_IMAGE_PULL_POLICY_ALWAYS
	case corev1.PullIfNotPresent:
		return runtimev2.ImagePullPolicy_IMAGE_PULL_POLICY_IF_NOT_PRESENT
	case corev1.PullNever:
		return runtimev2.ImagePullPolicy_IMAGE_PULL_POLICY_NEVER
	default:
		return runtimev2.ImagePullPolicy_IMAGE_PULL_POLICY_UNSPECIFIED
	}
}

func randHash() string {
	return shortHash(string(uuid.NewUUID()))
}

// shortHash is an 8-10 character, name-safe hash of s.
func shortHash(s string) string {
	h := fnv.New32a()
	_, _ = h.Write([]byte(s))
	return rand.SafeEncodeString(fmt.Sprint(h.Sum32()))
}

// ownerLabelValue fits an object name into a label value. Names over 63
// characters keep a prefix plus a hash of the full name.
func ownerLabelValue(name string) string {
	const maxLabelValue = 63
	if len(name) <= maxLabelValue {
		return name
	}
	hash := shortHash(name)
	return name[:maxLabelValue-len(hash)-1] + "-" + hash
}

// controllerUID returns the UID of rawObj's controller if its group and kind match.
// Owner indexes key on the UID because a delete and re-apply reuses the name:
// what the old object controlled is still there until the garbage collector
// reaches it, and none of it belongs to the new one.
func controllerUID(rawObj client.Object, gvk schema.GroupVersionKind) (string, bool) {
	for _, ref := range rawObj.GetOwnerReferences() {
		if ref.Controller != nil && *ref.Controller && ref.Kind == gvk.Kind {
			gv, err := schema.ParseGroupVersion(ref.APIVersion)
			if err == nil && gv.Group == gvk.Group {
				return string(ref.UID), true
			}
		}
	}

	return "", false
}

// isRefused reports whether the API server turned a write away, as admission
// (a webhook, a ValidatingAdmissionPolicy, a ResourceQuota) or validation does,
// rather than failing it in a way that a retry may get past.
func isRefused(err error) bool {
	return apierrors.IsForbidden(err) || apierrors.IsInvalid(err)
}

// recordRefused records a Warning on regarding for a write the API server
// refused; related names the object the refused write was for, if any.
func recordRefused(recorder events.EventRecorder, regarding, related runtime.Object, action, note string, err error) {
	if recorder == nil {
		return
	}
	recorder.Eventf(regarding, related, corev1.EventTypeWarning, "Failed"+action, action, "%s: %v", note, err)
}

// firstFailed returns the first of condTypes that is False, so a parent can
// say why a child is stuck rather than only that it is not ready yet.
func firstFailed(status *condition.ConditionedStatus, condTypes ...condition.ConditionType) (condition.Condition, bool) {
	for _, ct := range condTypes {
		if c := status.GetCondition(ct); c.Status == condition.ConditionFalse {
			return c, true
		}
	}
	return condition.Condition{}, false
}

func gvkForType(obj client.Object, scheme *runtime.Scheme) (schema.GroupVersionKind, error) {
	gvks, _, err := scheme.ObjectKinds(obj)
	if err != nil {
		return schema.GroupVersionKind{}, err
	}

	if len(gvks) == 0 {
		return schema.GroupVersionKind{}, fmt.Errorf("no GVK found for %T", obj)
	}

	return gvks[0], nil
}

func ResolveConfigFrom(ctx context.Context, kubeClient client.Client, namespace string, configFrom []corev1.LocalObjectReference) (map[string]string, error) {
	configs := make(map[string]string)
	for _, localRef := range configFrom {
		var config corev1.ConfigMap
		if err := kubeClient.Get(ctx, client.ObjectKey{Namespace: namespace, Name: localRef.Name}, &config); err != nil {
			return nil, err
		}
		for key, value := range config.Data {
			configs[key] = value
		}
	}
	return configs, nil
}

func ResolveSecretFrom(ctx context.Context, kubeClient client.Client, namespace string, secretFrom []corev1.LocalObjectReference) (map[string]string, error) {
	secrets := make(map[string]string)
	for _, localRef := range secretFrom {
		var secret corev1.Secret
		if err := kubeClient.Get(ctx, client.ObjectKey{Namespace: namespace, Name: localRef.Name}, &secret); err != nil {
			return nil, err
		}
		for key, value := range secret.Data {
			secrets[key] = string(value)
		}
	}
	return secrets, nil
}

// MergeMaps merges multiple maps of strings into a single map.
func MergeMaps(maps ...map[string]string) map[string]string {
	ret := make(map[string]string)

	for _, m := range maps {
		for k, v := range m {
			ret[k] = v
		}
	}

	return ret
}

func MaterializeImagePullSecret(ctx context.Context,
	kubeClient client.Client,
	namespace string,
	name string,
	image string,
) (*runtimev2.ImagePullSecret, error) {
	var secret corev1.Secret
	if err := kubeClient.Get(ctx, client.ObjectKey{Namespace: namespace, Name: name}, &secret); err != nil {
		return nil, err
	}
	if secret.Type != corev1.SecretTypeDockerConfigJson {
		return nil, fmt.Errorf("image pull secret %q is not of type %q", name, corev1.SecretTypeDockerConfigJson)
	}

	cfg := configfile.New("in-memory")
	if err := cfg.LoadFromReader(strings.NewReader(string(secret.Data[corev1.DockerConfigJsonKey]))); err != nil {
		return nil, fmt.Errorf("loading docker config json from secret %q: %w", name, err)
	}

	// Normalize the image reference to extract the registry domain
	// ex: "ubuntu:latest" -> "docker.io/ubuntu:latest"
	registryRef, err := reference.ParseNormalizedNamed(image)
	if err != nil {
		return nil, fmt.Errorf("parsing image reference %q: %w", image, err)
	}

	// extract the domain from the normalized reference
	// assume the default docker registry if none is specified
	configKey := getAuthConfigKey(reference.Domain(registryRef))
	// Only the secret's own auths. Its credsStore and credHelpers name programs
	// on the operator's PATH, and DOCKER_AUTH_CONFIG holds the operator's own
	// credentials: a Workload's secret must reach neither.
	authConfig, err := credentials.NewFileStore(cfg).Get(configKey)
	if err != nil {
		return nil, fmt.Errorf("getting auth config for image %q: %w", image, err)
	}

	return &runtimev2.ImagePullSecret{
		Username: authConfig.Username,
		Password: authConfig.Password,
	}, nil
}

func getAuthConfigKey(domainName string) string {
	if domainName == "docker.io" || domainName == "index.docker.io" {
		return "https://index.docker.io/v1/"
	}
	return domainName
}

func MaterializeConfigLayer(ctx context.Context,
	kubeClient client.Client, namespace string, configLayer *runtimev1alpha1.ConfigLayer,
) (map[string]string, error) {
	ret := make(map[string]string)
	if configLayer == nil {
		return ret, nil
	}

	ret = MergeMaps(ret, configLayer.Config)

	configs, err := ResolveConfigFrom(ctx, kubeClient, namespace, configLayer.ConfigFrom)
	if err != nil {
		return nil, fmt.Errorf("resolving local resources config: %w", err)
	}
	ret = MergeMaps(ret, configs)

	secrets, err := ResolveSecretFrom(ctx, kubeClient, namespace, configLayer.SecretFrom)
	if err != nil {
		return nil, fmt.Errorf("resolving local resources secret: %w", err)
	}
	ret = MergeMaps(ret, secrets)

	return ret, nil
}

func rolloutChildName(parent, key string) string {
	revision := sha256.Sum256([]byte(key))
	const maxPrefix = 253 - 11
	if len(parent) > maxPrefix {
		parent = strings.TrimRight(parent[:maxPrefix], "-.")
	}
	return fmt.Sprintf("%s-%x", parent, revision[:5])
}
