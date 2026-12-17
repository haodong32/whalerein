# R8 consumer rules for :stream-markdown-compose.
#
# The module itself has no reflection, no JNI and no bundled math engine: math
# typesetting is supplied by the host through `com.whalerein.streammarkdown.math.MathRenderer`.
# A host implementation that adds a typesetting engine must ship its own rules.

# Keep the public model/theme/config classes so a consumer that reflects over the
# IR (debug tooling, serialization tests) is not affected by shrinking.
-keep public class com.whalerein.streammarkdown.model.** { public *; }
-keep public class com.whalerein.streammarkdown.theme.** { public *; }
