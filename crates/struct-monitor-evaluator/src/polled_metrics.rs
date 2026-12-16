//! Metric names used to decide which checks wait for cloud polling.
//!
//! Keep these names in sync with the metrics each provider collects. The test
//! below checks the number of names per provider.

/// `(cloud, metric name)`, sorted by cloud then name.
pub const POLLED_METRICS: &[(&str, &str)] = &[
    ("aws", "aws_apigateway_4xx_sum"),
    ("aws", "aws_apigateway_4xxerror_sum"),
    ("aws", "aws_apigateway_5xx_sum"),
    ("aws", "aws_apigateway_5xxerror_sum"),
    ("aws", "aws_apigateway_count_sum"),
    ("aws", "aws_apigateway_integrationlatency_average"),
    ("aws", "aws_apigateway_latency_average"),
    ("aws", "aws_apigateway_latency_p99"),
    ("aws", "aws_applicationelb_healthyhostcount_minimum"),
    ("aws", "aws_applicationelb_httpcode_elb_5xx_count_sum"),
    ("aws", "aws_applicationelb_httpcode_target_4xx_count_sum"),
    ("aws", "aws_applicationelb_httpcode_target_5xx_count_sum"),
    ("aws", "aws_applicationelb_rejectedconnectioncount_sum"),
    ("aws", "aws_applicationelb_requestcount_sum"),
    ("aws", "aws_applicationelb_targetresponsetime_average"),
    ("aws", "aws_applicationelb_targetresponsetime_p99"),
    ("aws", "aws_applicationelb_unhealthyhostcount_maximum"),
    ("aws", "aws_bedrock_inputtokencount_sum"),
    ("aws", "aws_bedrock_invocationclienterrors_sum"),
    ("aws", "aws_bedrock_invocationlatency_average"),
    ("aws", "aws_bedrock_invocations_sum"),
    ("aws", "aws_bedrock_invocationservererrors_sum"),
    ("aws", "aws_bedrock_invocationthrottles_sum"),
    ("aws", "aws_bedrock_outputtokencount_sum"),
    ("aws", "aws_dynamodb_consumedreadcapacityunits_sum"),
    ("aws", "aws_dynamodb_consumedwritecapacityunits_sum"),
    ("aws", "aws_dynamodb_readthrottleevents_sum"),
    ("aws", "aws_dynamodb_writethrottleevents_sum"),
    ("aws", "aws_ebs_burstbalance_average"),
    ("aws", "aws_ebs_volumequeuelength_average"),
    ("aws", "aws_ebs_volumereadbytes_sum"),
    ("aws", "aws_ebs_volumereadops_sum"),
    ("aws", "aws_ebs_volumewritebytes_sum"),
    ("aws", "aws_ebs_volumewriteops_sum"),
    ("aws", "aws_ec2_cpucreditbalance_average"),
    ("aws", "aws_ec2_cpuutilization_average"),
    ("aws", "aws_ec2_networkin_sum"),
    ("aws", "aws_ec2_networkout_sum"),
    ("aws", "aws_ec2_statuscheckfailed_instance_maximum"),
    ("aws", "aws_ec2_statuscheckfailed_maximum"),
    ("aws", "aws_ec2_statuscheckfailed_system_maximum"),
    ("aws", "aws_ecs_cpuutilization_average"),
    ("aws", "aws_ecs_memoryutilization_average"),
    ("aws", "aws_elasticache_cpuutilization_average"),
    ("aws", "aws_elasticache_currconnections_average"),
    (
        "aws",
        "aws_elasticache_databasememoryusagepercentage_average",
    ),
    ("aws", "aws_elasticache_enginecpuutilization_average"),
    ("aws", "aws_elasticache_evictions_sum"),
    ("aws", "aws_elasticache_freeablememory_average"),
    ("aws", "aws_elasticache_replicationlag_maximum"),
    ("aws", "aws_lambda_concurrentexecutions_maximum"),
    ("aws", "aws_lambda_duration_average"),
    ("aws", "aws_lambda_duration_p99"),
    ("aws", "aws_lambda_errors_sum"),
    ("aws", "aws_lambda_invocations_sum"),
    ("aws", "aws_lambda_iteratorage_maximum"),
    ("aws", "aws_lambda_throttles_sum"),
    ("aws", "aws_networkelb_activeflowcount_average"),
    ("aws", "aws_networkelb_healthyhostcount_minimum"),
    ("aws", "aws_networkelb_newflowcount_sum"),
    ("aws", "aws_networkelb_processedbytes_sum"),
    ("aws", "aws_networkelb_unhealthyhostcount_maximum"),
    ("aws", "aws_rds_cpuutilization_average"),
    ("aws", "aws_rds_databaseconnections_average"),
    ("aws", "aws_rds_diskqueuedepth_average"),
    ("aws", "aws_rds_freeablememory_average"),
    ("aws", "aws_rds_freestoragespace_minimum"),
    ("aws", "aws_rds_readiops_average"),
    ("aws", "aws_rds_readlatency_average"),
    ("aws", "aws_rds_replicalag_maximum"),
    ("aws", "aws_rds_serverlessdatabasecapacity_average"),
    ("aws", "aws_rds_volumebytesused_average"),
    ("aws", "aws_rds_writeiops_average"),
    ("aws", "aws_rds_writelatency_average"),
    ("aws", "aws_sqs_approximateageofoldestmessage_maximum"),
    (
        "aws",
        "aws_sqs_approximatenumberofmessagesnotvisible_maximum",
    ),
    ("aws", "aws_sqs_approximatenumberofmessagesvisible_maximum"),
    ("aws", "aws_sqs_numberofmessagesdeleted_sum"),
    ("aws", "aws_sqs_numberofmessagesreceived_sum"),
    ("aws", "aws_sqs_numberofmessagessent_sum"),
    ("azure", "azure_active_connections_average"),
    ("azure", "azure_activetimeseriespercentutilization_average"),
    ("azure", "azure_availability_average"),
    ("azure", "azure_azureopenaiavailabilityrate_average"),
    ("azure", "azure_azureopenairequests_total"),
    ("azure", "azure_azureopenaittltinms_average"),
    ("azure", "azure_cachelatency_average"),
    ("azure", "azure_connectedclients_minimum"),
    ("azure", "azure_connections_failed_total"),
    ("azure", "azure_cpu_percent_average"),
    ("azure", "azure_cpupercentage_average"),
    ("azure", "azure_disk_iops_consumed_percentage_average"),
    ("azure", "azure_eventsdropped_maximum"),
    ("azure", "azure_eventsperminuteingested_maximum"),
    (
        "azure",
        "azure_eventsperminuteingestedpercentutilization_average",
    ),
    ("azure", "azure_evictedkeys_total"),
    ("azure", "azure_http5xx_total"),
    ("azure", "azure_ingresscpupercentage_average"),
    ("azure", "azure_ingressmemorypercentage_average"),
    ("azure", "azure_is_db_alive_minimum"),
    ("azure", "azure_maximum_used_transactionids_maximum"),
    ("azure", "azure_memory_percent_average"),
    ("azure", "azure_memorypercentage_average"),
    ("azure", "azure_replicas_maximum"),
    ("azure", "azure_requests/count_count"),
    ("azure", "azure_requests/failed_count"),
    ("azure", "azure_requests_total"),
    ("azure", "azure_responsetime_average"),
    ("azure", "azure_restartcount_maximum"),
    ("azure", "azure_runlatency_average"),
    ("azure", "azure_runsfailed_total"),
    ("azure", "azure_runsstarted_total"),
    ("azure", "azure_runthrottledevents_total"),
    ("azure", "azure_serverload_average"),
    ("azure", "azure_storage_percent_average"),
    ("azure", "azure_totaltokens_total"),
    ("azure", "azure_txlogs_storage_used_average"),
    ("azure", "azure_usedmemorypercentage_average"),
    ("azure", "azure_workingsetbytes_average"),
    ("gcp", "gcp_cloudsql_database_cpu_utilization_mean"),
    ("gcp", "gcp_cloudsql_database_disk_utilization_max"),
    ("gcp", "gcp_cloudsql_database_memory_utilization_mean"),
    ("gcp", "gcp_cloudsql_database_network_connections_mean"),
    ("gcp", "gcp_cloudsql_database_postgresql_num_backends_mean"),
    ("gcp", "gcp_cloudsql_database_replication_replica_lag_max"),
    ("gcp", "gcp_cloudsql_database_up_min"),
    (
        "gcp",
        "gcp_pubsub_subscription_dead_letter_message_count_sum",
    ),
    (
        "gcp",
        "gcp_pubsub_subscription_num_undelivered_messages_max",
    ),
    (
        "gcp",
        "gcp_pubsub_subscription_oldest_unacked_message_age_max",
    ),
    ("gcp", "gcp_pubsub_topic_send_request_count_sum"),
    ("gcp", "gcp_redis_clients_connected_max"),
    ("gcp", "gcp_redis_stats_evicted_keys_sum"),
    ("gcp", "gcp_redis_stats_memory_usage_ratio_max"),
    ("gcp", "gcp_redis_stats_reject_connections_count_sum"),
    ("gcp", "gcp_run_container_cpu_utilizations_p99"),
    ("gcp", "gcp_run_container_instance_count_max"),
    ("gcp", "gcp_run_container_memory_utilizations_p99"),
    ("gcp", "gcp_run_request_count_sum"),
    ("gcp", "gcp_run_request_latencies_p50"),
    ("gcp", "gcp_run_request_latencies_p99"),
];

/// The clouds the poll writes for.
pub const PROVIDERS: &[&str] = &["aws", "azure", "gcp"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_cloud_keeps_its_count_of_names() {
        assert_eq!(
            POLLED_METRICS
                .iter()
                .filter(|(cloud, _)| *cloud == "aws")
                .count(),
            80
        );
        assert_eq!(
            POLLED_METRICS
                .iter()
                .filter(|(cloud, _)| *cloud == "azure")
                .count(),
            39
        );
        assert_eq!(
            POLLED_METRICS
                .iter()
                .filter(|(cloud, _)| *cloud == "gcp")
                .count(),
            21
        );
    }
}
