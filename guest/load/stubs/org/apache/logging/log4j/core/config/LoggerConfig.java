package org.apache.logging.log4j.core.config;

/** Compile-only stub, with the server's signatures. */
public class LoggerConfig {
    public native void addAppender(
            org.apache.logging.log4j.core.Appender appender,
            org.apache.logging.log4j.Level level,
            org.apache.logging.log4j.core.Filter filter);

    public native boolean isAdditive();

    public native void removeAppender(String name);
}
