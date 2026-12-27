# Called from Rust.
-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }
-keep class com.dangeredwolf.starport.model.Core { native <methods>; }

# JNA finds these by name.
-keep class com.sun.jna.** { *; }
-keep class com.dangeredwolf.starport.core.** { *; }
-dontwarn java.awt.**
