# Release shrinking (R8). The Rust core is reached through UniFFI's generated
# Kotlin bindings (package app.archdesk.core), which call the native library
# through JNA: JNA finds Structure fields, callback interfaces and native
# method signatures by reflection, so neither side may be renamed or removed.
-keep class com.sun.jna.** { *; }
-keep class * implements com.sun.jna.** { *; }
-keep class app.archdesk.core.** { *; }
-keepclassmembers class * extends com.sun.jna.Structure { public *; }

# JNA references desktop-only classes that do not exist on Android.
-dontwarn java.awt.**
-dontwarn com.sun.jna.**
