package org.apache.logging.log4j.core.config;

/** Compile-only stub, with the server's signatures. */
public interface Configuration {
    java.util.Map<String, LoggerConfig> getLoggers();

    LoggerConfig getRootLogger();
}
